# Updating neo-node and recovering a previous binary

An upgrade takes effect when the serving process restarts. The built-in supervisor restarts it after a live swap. For manual installation or rollback, restart the service yourself. Plan for downtime and verify that you can restore your data and wallet backups before maintenance.

**Upgrading from v1.2.0?** That binary lacks the `upgrade` commands and `--autoupgrade`. Download the [v1.3.0 release](https://github.com/r3e-network/neo-rs/releases/tag/v1.3.0) for your platform and check the archive against `SHA256SUMS.txt`. Extract it to a separate directory. Use the new executable for `--check-config` with your existing configuration and working directory. Follow [Before switching](#before-switching) and replace the stopped service's binary manually or through your deployment manager. Retain the old executable and a restorable backup.

| Operation | Command or guide |
| --- | --- |
| Check only | `neo-node upgrade check --json` |
| Check, verify and install eligible official releases | `neo-node --autoupgrade` |
| Start draining at or after a specified height | `neo-node --supervise` and [a height-scheduled plan](#scheduled) |
| Replace or roll back a root Compose image | [Container rollout](#container-rollout) |
| Rotate independent exchange gateways | [Rolling upgrades](#rolling) |
| Replace or restore a local binary manually | [Manual installation](#manual) |
| Recover a stopped systemd node after a swap | [Host recovery](#failed-swap) |

## Automatic release checks

If `neo-node upgrade check --json` reports a GitHub HTTP error, the release status is unknown. When the error shows a positive retry delay, wait at least that many seconds before checking again.

Automatic updates are off by default. Add `--autoupgrade` to the existing N3 launch command, either before or after `run`. It enables supervision. It does not start the Web console, explorer or Agent, and neither `--supervise` nor `--autopilot` enables release checks.

```bash
# Verify the current configuration and print one JSON compatibility report.
neo-node run --config /etc/neo-node/config.toml --autoupgrade --check-config

# Launch the serving node once. Give each installation its own upgrade directory.
neo-node run --config /etc/neo-node/config.toml --autoupgrade \
  --upgrade-dir /var/lib/neo-node/upgrades --shutdown-drain-secs 15

# From a second terminal on the same host.
neo-node upgrade status --upgrade-dir /var/lib/neo-node/upgrades --json
```

- Run as the service account. It must be able to execute staged binaries and write the managed upgrade directory and installation directory. Allow space for the archive, scratch files, installation copy, backups and rollback. A running supervisor can keep the old executable's disk space in use after replacement. The Unix build uses `tar` with gzip support. The [packaged systemd example](../deployment/systemd/neo-node.service) intentionally protects `/usr/local/bin`. For a read-only container, a managed package or that service as shipped, use a rollout by the deployment manager.
- Use explicit private paths on the same volume. With `--autoupgrade`, `--check-config` checks the directory and existing ancestors without creating missing directories or testing write access. The default is `NEO_UPGRADE_DIR` or `~/.neo-node/upgrades`. Do not share one upgrade directory between unrelated installations or run a second supervisor for the same service. On Windows, a running supervisor image can remain mapped until the service exits. Check warnings about displaced files if the directories are on different volumes.
- Automatic updates apply to a live N3 node. Run one-shot commands, local `devnet` launchers, the NeoFS storage process and fixed NCSP imports separately. The native NeoFS executable has its own release cycle.
- For a [snapshot replacement](DEPLOYMENT.md#ncsp-service-bootstrap), complete `ncsp stage` or a one-shot `--import-only` run before starting the supervised service. Remove the fixed NCSP file or URL, including a profile's explicit `[fast_sync] url`. Retain any required policy, pins and store paths. A supervised child can exit 78 on a conflicting fixed snapshot. The default automatic catalog on eligible fresh storage is compatible with supervision.
- Regular nodes check at startup and then every six hours. Consensus, candidate, Oracle and state-validator roles wait 30–929 seconds before the first check. The same delay applies when a legacy configuration or plugin enables dBFT, Oracle or state signing, including a dBFT controller awaiting manual activation. This spreads requests across a fleet but cannot guarantee quorum. Coordinate upgrades of validators and redundant gateways one at a time.
- A failed check keeps the process running. Retries start at 15 minutes and double to six hours. A longer [GitHub rate-limit delay](https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api) takes precedence. After a swap attempt the same supervisor defers automatic checks for six hours. A manual plan can still trigger during this interval.
- `upgrade status --json` reports the last check under `autoupgrade`. `current` means no newer stable version was found. `manual_plan`, `manual_upgrade_required` and `rolled_back` identify deferrals. `rate_limited` and `failed` identify retries. `next_check_at_ms` gives the scheduled Unix time in milliseconds when available. `staged` records a handoff. Confirm installation using `state.active_version`, the running node's health report and recent rollback times. Top-level `current_version` identifies the CLI you invoked. An [Agent](AGENT_GUIDE.md) can read a limited view with `neo_get_upgrade_status`. In `neo_get_runtime_config`, `autoupgrade` reports operator intent and `autoupgrade_active` indicates whether the supervisor provisioned the checker for this run. For example, if the working directory cannot be allocated, the node can serve with the checker disabled. Historical status remains on disk.

For a systemd unit with `Type=notify`, the supervisor stays in place during a swap and forwards the child's notifications. It reports `STATUS=Applying node upgrade` and forwards `READY=1` with `STATUS=Node running` only when a child reports readiness. That child may be the restored version. Check the running version and the health port's `/readyz` separately. Generated units omit the fixed watchdog when using the built-in supervisor. If a custom unit enables one, allow for gaps during replacement and cold startup. The parent sends no independent keepalives.

A stop request received by the supervisor while the child is draining takes priority over the swap. The supervisor treats the internal swap exit code 75 as a clean stop in this case. Other errors still surface, including 137 after a child is killed with SIGKILL on Linux. Check `upgrade status --json` before restarting. A manual plan remains staged and may trigger again on startup. Its `trigger_pid` records which child acknowledged the plan. It does not indicate that the new binary was installed.

### What the node accepts

Only the [latest published stable release](https://docs.github.com/en/rest/releases/releases#get-the-latest-release) from [r3e-network/neo-rs](https://github.com/r3e-network/neo-rs/releases) is considered. The candidate must be newer by SemVer precedence and have the same major version. For 0.x the minor version must also match. Supported release targets are GNU/Linux and macOS on x86-64 or arm64, and Windows x86-64 MSVC. A different target or a major version transition needs a manual rollout.

The updater matches the platform archive and its `.sha256` sidecar by name and URL, compares their sizes and SHA-256 digests with the GitHub release metadata, and checks the archive against the sidecar before extraction. Metadata is limited to 1 MiB and the archive and executable to 256 MiB each. The checks trust the repository's publisher and GitHub over HTTPS. Both hashes come from this channel. Deployments requiring an independent signature or a separate approval should verify the artifact externally and use `upgrade stage --binary … --sha256 …`.

The child runs the downloaded binary with `--version` and then `--check-config` plus its launch arguments. A compatibility report showing a schema change or missing compiled capability yields `manual_upgrade_required`. A candidate that rejects an option or the configuration before producing a report yields `failed` and will be retried. For example, a build without HSM support cannot parse `--hsm`. Check the release build flags and arrange a compatible manual rollout for custom builds.

A failed preflight leaves the running process in place. A successful preflight cannot prove wallet unlock, schema migration safety, quorum or ledger progress. Continue to monitor those after restart.

The supervisor checks the child's private handoff, original executable and candidate again after draining. A manual plan in the watched directory takes priority before checking for a release, before initiating an automatic drain and after draining. A rollback recorded there blocks automatic reinstallation of that SemVer and older releases. To withdraw consent, remove `--autoupgrade` and restart the service. Retain `--supervise` if the service should continue watching for manual plans.

### Publication and backfills

The release workflow in the source tree (`.github/workflows/release.yml`) checks the tag against the package version. For a release tag, `docker-release` waits for `publish-assets` to succeed after the native and WASM builds. A failed publication blocks the image job. A completed GitHub release can still precede a delayed or failed image push. Confirm the `linux/amd64` image is available and record its digest before scheduling a rollout.

Only a stable tag push can promote the Docker `latest` tag or request GitHub's [latest release designation](https://docs.github.com/en/rest/releases/releases#update-a-release). The default versioned image tag replaces `+` with `_` in build metadata. A manual backfill can skip Docker or specify another image tag without moving `latest`. A manual branch build without a release tag skips asset publication and defaults to `dev-<short commit>`. Prereleases stay outside automatic upgrade selection.

The native archive includes the [Agent guide](AGENT_GUIDE.md), five read-only Python clients (monitor, consensus, receipt, scan and council), the [outbox connector](EXCHANGE_INTEGRATION.md) and the [rolling upgrade script](../scripts/rolling-upgrade.sh). It also includes the offline `scripts/verify_ncsp.py` client. Supply any [SP1 host and proofs](fast-sync.md#restore-role-indexes-with-ncsp-v4) separately. Extract the archive to get these files. The one-line installers install binaries and an example configuration. Automatic upgrades replace only the `neo-node` executable. Update the scripts and guides separately when changing protocol versions.

New releases stay in draft until the platform bundles, checksums and any included installers are uploaded. Re-run the same workflow after a partial failure to resume its own draft. When manually replacing published assets, allow for temporarily inconsistent metadata while the upload is in progress. Nodes defer an inconsistent download. A published artifact obtained earlier may differ even when its version is unchanged.

## Before switching

Check `neo_schema.json` and the release notes for your storage backend. A binary rollback does not restore chain data. A compatible schema is required for the unattended path. Preserve consensus records, wallets, configuration and data volumes separately. Configure verified mempool persistence if pending transactions must survive restarts. Check index coverage, replay and transaction receipts after any restart.

**Choose the staging directory before running `upgrade stage`.** Both `--supervise` and `--autoupgrade` watch for manual plans in their upgrade directory. A plan without `--apply-at-height` can start a drain on the very next poll. To stage ahead of maintenance, set a future height or use a separate directory that no supervisor watches. Keep the same directory for the corresponding status, apply and rollback commands.

For an operator-controlled rollout, turn off automatic updates on the affected installations first. A supervisor cannot see plans or rollback records in a different directory. Check for pending plans before switching methods.

<a id="container-rollout"></a>

## Root Compose image rollout and rollback

The root Compose project builds a local image. The exchange pair uses a separate [rolling procedure](#rolling). For either deployment, [verify the old network and ledger path](DEPLOYMENT.md#image-upgrades), record the project name and ordered Compose files, and keep a tested backup. Avoid `down -v` and never run two nodes against the same writable ledger.

Retain the running image under a local tag **before** rebuilding. Run in the existing root project directory.

```bash
before=$(docker inspect --format '{{.Image}}' neo-rust-node) &&
  saved="neo-rust-node:rollback-${before#sha256:}" &&
  docker image tag "$before" "$saved" && printf 'Previous image %s\n' "$saved"
```

Record that tag and keep the image on the host. Save this override as `compose.image.yml`. It adds a deployment-specific setting to the root project.

```yaml
services:
  neo-node:
    image: ${NEO_DEPLOY_IMAGE:?set NEO_DEPLOY_IMAGE}
```

Build the candidate with the original files or pull an approved image by digest. Preview it on disposable storage, then set `NEO_DEPLOY_IMAGE` in the project's `.env` to the local tag or full `repository@sha256:…` reference. Include all existing overrides before the new file. Keep the same project name.

```bash
unset NEO_DEPLOY_IMAGE
node_stack=(docker compose -f docker-compose.yml -f compose.image.yml)
"${node_stack[@]}" ps
"${node_stack[@]}" config --images
```

Stop if the service or resolved image is unexpected. Drain traffic before this single-node restart. Use the configured health port if it differs from 9090.

```bash
"${node_stack[@]}" up -d --no-deps --no-build --pull never neo-node &&
  docker inspect --format '{{.Image}}' neo-rust-node
# Run once the listener is up. A syncing node can return 503.
curl --noproxy '*' -fsS http://127.0.0.1:9090/healthz
```

Wait for readiness and check the version and advancing height before restoring traffic. To roll back, first verify the old image can read the current schema. Restore the previous Compose files and settings, including the original network, backend and path. Older entrypoints can handle empty environment values differently. Set `NEO_DEPLOY_IMAGE` to the saved tag and repeat the checks and restart with the image override last. Keep this override in future deployments. If storage is incompatible, restore a verified backup on a separate volume before switching.

<a id="rolling"></a>

## Rolling upgrades for exchange gateways

Use two independent nodes behind a load balancer probing `/healthz`. The script requires Bash, curl and Python 3. Give it the two distinct per-node readiness URLs, without proxying or redirects. The example [Compose deployment](../deployment/exchange/docker-compose.yml) sets a 15-second drain. Set a drain time appropriate to the probe interval and existing connections. Replace the illustrative version and paths below with the release you have approved.

Record the previous image digest of **each** gateway before pulling new images. For the supplied container names, use the following commands and retain the matching repository references.

```bash
docker image inspect --format '{{json .RepoDigests}}' "$(docker inspect --format '{{.Image}}' neo-exchange-a)"
docker image inspect --format '{{json .RepoDigests}}' "$(docker inspect --format '{{.Image}}' neo-exchange-b)"
```

For the base Compose file alone, run the following from the root of the existing deployment. Omit `--compose-file` to use the same default path. If you use overlays or a custom project name, follow the next example instead.

```bash
bash scripts/rolling-upgrade.sh docker \
  --compose-file deployment/exchange/docker-compose.yml \
  --image ghcr.io/r3e-network/neo-rs:v1.3.0 \
  --expect-version 1.3.0
```

For an existing Compose project with overrides, **pass every file in its original order**, including any automatically loaded override. The script uses explicit `-f` arguments, so omitted files can drop webhook settings or mounts during recreation. Use the existing project name to retain the same volumes. Without `--project-name`, Compose resolves it as usual, including `COMPOSE_PROJECT_NAME`.

If you use the [Agent overlay](EXCHANGE_INTEGRATION.md), include
`compose.agent.yml` in the same position in every preview and rollout.
Keep the deployed script paths and token mounts together. Start a new
one-shot client after replacing the corresponding gateway so that it
uses the new container's network namespace.

This example starts in the live `deployment/exchange` directory and assumes the project is named `exchange` with both the [webhook override](EXCHANGE_DEPLOYMENT.md#webhook-override) and [monitoring](EXCHANGE_DEPLOYMENT.md#7-monitor-both-exchange-gateways). Adapt the project and files in both commands. Check that `ps` shows both existing gateways and that each gateway resolves to the approved image.

```bash
project=exchange
image=ghcr.io/r3e-network/neo-rs:v1.3.0
stack=(docker compose --project-name "$project" -f docker-compose.yml -f compose.webhook.yml -f compose.monitoring.yml)
"${stack[@]}" ps
NEO_IMAGE="$image" "${stack[@]}" config --images
```

Stop if the project or images differ from the plan. In the same shell, run the script with the identical file list. It reuses these options for the pull and both gateway updates.

```bash
bash ../../scripts/rolling-upgrade.sh docker --project-name "$project" \
  --compose-file docker-compose.yml --compose-file compose.webhook.yml \
  --compose-file compose.monitoring.yml --image "$image" --expect-version 1.3.0
```

**Persist the image after both gateways pass.** The script exports `NEO_IMAGE` only for its own run. Keep the old image reference for rollback and change `NEO_IMAGE=` in the project's `.env` or managed configuration to the approved tag or digest. An unchanged pin can roll the gateways back on the next `up`. If the rollout stops midway, check the running images and readiness on both nodes before reconciling the deployment.

Verify the saved `.env` without a shell override. For the base file alone, run `env -u NEO_IMAGE docker compose -f deployment/exchange/docker-compose.yml config --images` from the deployment root. For the multi-file example, run `env -u NEO_IMAGE "${stack[@]}" config --images` from the same shell in `deployment/exchange`.

**Recover a partial Compose rollout.** The script needs two healthy peers at entry and does not revert a failed gateway. If A failed and B still serves, keep B in rotation. After checking schema compatibility and restoring A's previous settings, use the same `stack` array with the previous image available locally. For the base file alone, define `stack=(docker compose -f deployment/exchange/docker-compose.yml)` in the deployment root. Substitute `neo-exchange-b` and port 9091 if only B needs repair.

```bash
read -r -p 'Previous image including repository and digest ' previous &&
  docker image inspect --format '{{.Id}}' "$previous" &&
  NEO_IMAGE="$previous" "${stack[@]}" up -d --no-deps --no-build --pull never neo-exchange-a
# Check this gateway directly once its listener is up.
curl --noproxy '*' -fsS http://127.0.0.1:9090/healthz
```

Recheck the version, index progress and receipts before returning that gateway to service. Once both are healthy, use the rolling procedure with the chosen image and version to reconcile the pair. Persist the final selection.

In systemd mode, `--version` stages and applies the release once to the `neo-node` executable on the script's `PATH`. Confirm both units use that installation, the operator can replace it, and no other updater modifies the shared executable. The script creates and prints an independent `rolling.*` directory below `NEO_UPGRADE_DIR` or `.neo-upgrade`. Keep this directory for `upgrade rollback --upgrade-dir …`. It is separate from the automatic update history. The preflight checks the candidate version. Validate each service's configuration separately. For installations on different hosts, manage the binaries and restart each service on its own host.

```bash
# Two local systemd units sharing one installed executable.
NEO_UPGRADE_DIR=/var/lib/neo-node/rolling \
bash scripts/rolling-upgrade.sh systemd \
  --service-a neo-exchange-a.service --health-a http://127.0.0.1:9090/healthz \
  --service-b neo-exchange-b.service --health-b http://127.0.0.1:9091/healthz \
  --version v1.3.0 --expect-version 1.3.0
```

The [rolling upgrade script](../scripts/rolling-upgrade.sh) follows this sequence.

1. Require HTTP 200 and a top-level `healthy: true` in each health response. When present, `rpc_enabled` must be true and `role` must be `exchange`, `archive` or `full`. Older probes can omit these fields. Check both peers before preparation and again after the image pull or binary download.
2. In systemd mode, apply the staged version and check both running services again before restarting A. Without `--version` the script only restarts the two units.
3. Restart A. Wait for three consecutive readiness checks on A, including the top-level `version` when selected. For systemd installations this defaults to the staged version, including when using `--version latest`. For Docker images pass `--expect-version`. Verify both gateways again before restarting B.
4. Restart B. Wait for three consecutive checks on B and recheck both gateways with the expected version. A failed transition stops the script. Inspect both services before retrying or rolling back.

The probes sample points in time. Monitor the serving peer and the load balancer throughout. Health thresholds and drain times come from the service configuration. Check authenticated RPC and an existing receipt on each gateway after restart. A passing probe cannot establish which exchange methods or historical indexes the installation provides.

---

<a id="scheduled"></a>

## Height-scheduled installation with `--supervise`

For single nodes or scheduled Neo N3 hard fork upgrades, run `neo-node` under its built-in supervisor.

```bash
neo-node --supervise --network mainnet \
  --config /etc/neo-node/config.toml \
  --upgrade-dir /var/lib/neo-node/upgrades \
  --shutdown-drain-secs 15
```

### Stage the candidate

From a second terminal, choose **one** source below. A new plan replaces the previous one. Set the example height to a future height on your network. Without `--apply-at-height`, a supervised node starts draining as soon as the plan is detected.

```bash
# Optionally check for a newer GitHub release and inspect the local schema.
neo-node upgrade check --storage /var/lib/neo-node

# Download a release and verify it before publishing the plan.
neo-node upgrade stage \
  --version v1.3.0 \
  --config /etc/neo-node/config.toml \
  --upgrade-dir /var/lib/neo-node/upgrades \
  --apply-at-height 16000000
```

For a locally supplied executable, set `EXPECTED_SHA256` to its approved 64-digit hexadecimal digest.

```bash
neo-node upgrade stage \
  --binary /path/to/audited/neo-node \
  --sha256 "${EXPECTED_SHA256:?set the approved executable digest}" \
  --config /etc/neo-node/config.toml \
  --upgrade-dir /var/lib/neo-node/upgrades \
  --apply-at-height 16000000
```

Manual staging runs the candidate's `--version` and, when `--config` is supplied, `--config PATH --check-config`. This check can open the configured log file. Verify any additional launch overrides separately. The version label supplied with a local `--binary` is optional. Omit it to record the version reported by the executable.

### Automatic Swap & Canary Probation Rollback

1. The child checks for a plan every two seconds. Once the height condition is met, it acknowledges the verified plan, drains requests, flushes the configured stores and indexers, and attempts to save the mempool if persistence is enabled. A clean swap shutdown exits with code **`75`** (`EX_TEMPFAIL`). The node may commit additional blocks during that interval.
   If the scheduled file and the installed executable have the same SHA-256 at the trigger height, the child clears that exact plan, keeps the prior backup and continues serving without a drain or restart. A future plan remains pending until its height is reached.
2. The `--supervise` parent rechecks the child's acknowledgement and the staged binary's SHA-256, prepares a local recovery image, saves an independent copy under `<upgrade-dir>/backups/`, replaces the executable and respawns immediately. Replacing or removing the plan during drain restarts the current binary. A replacement plan remains scheduled for the next child.
3. The supervisor attempts rollback if the new binary cannot start, crashes or exits with a fatal configuration error (`78`) during probation. The window starts at process launch and defaults to **120 s** (`NEO_UPGRADE_CANARY_SECS`). Before restoring, the supervisor checks the recorded installation and verifies the backup. It uses the local recovery image only when that file has the same verified digest. A successful rollback records the failure in `upgrade-state.json`. The supervisor then tries to start the previous binary. It preserves any later manual plan, which may trigger on the next child. Confirm that the node is healthy and making progress. A running but stalled process can outlive probation.

**Space during a swap.** With either `--supervise` or `--autoupgrade`, the supervisor keeps a temporary recovery file on the installation volume until probation ends. On Unix it can retain the current executable through a private hard link. Windows and filesystems without suitable links need an extra copy up front. If preparation fails, the supervisor keeps the installed program and tries to restart it. Check the log and `upgrade status --json` before restaging a failed plan.

Keep free space on both volumes for staging, backups, metadata and the outgoing program during rollback. A changed or missing recovery image requires copying the verified backup. A damaged backup stops rollback even when the temporary image is intact. Temporary recovery files are released after probation or a normal shutdown. Do not rely on them after a host crash. See [host recovery](#failed-swap).

---

<a id="manual"></a>

## Manual installation and rollback

Use a dedicated directory outside any supervised plan directory. A candidate passes preflight before publication under `staged/neo-node-<sha256>` (with `.exe` on Windows). A failed preflight leaves the previous plan intact. **Stop on a staging error** and inspect `staged_plan` before continuing. Manual `upgrade apply` installs the current plan immediately, even if it specifies a future height. Manual installation has no supervised canary window.

```bash
neo-node upgrade stage --version latest --config /etc/neo-node/config.toml --upgrade-dir /var/lib/neo-node/manual
neo-node upgrade status --upgrade-dir /var/lib/neo-node/manual --storage /var/lib/neo-node --json
```

Once the staged version and target match the intended deployment, apply and restart. This example assumes the service runs the same executable as the CLI.

```bash
neo-node upgrade apply --upgrade-dir /var/lib/neo-node/manual && systemctl restart neo-node
neo-node upgrade status --upgrade-dir /var/lib/neo-node/manual --json
```

If health or chain progress fails after restart, inspect the backup and any pending plan before reverting. A successful manual rollback clears the manual plan in that directory. A repeat request when the installed bytes already match the verified backup returns an error and preserves the existing failure record and any later plan. If the installation file is missing, the retained backup can still restore it.

```bash
neo-node upgrade rollback --upgrade-dir /var/lib/neo-node/manual && systemctl restart neo-node
```

For a separate management tool, stage into the target installation's own unwatched directory and pass the same `--install-path` on apply and rollback. The previous version may be unknown when the old target differs from both the tool and the last managed build. Restart the target service after each change.

```bash
neo-node upgrade stage --version latest --config /srv/validator/node.toml --upgrade-dir /srv/validator/manual &&
  neo-node upgrade apply --upgrade-dir /srv/validator/manual --install-path /srv/validator/bin/neo-node
neo-node upgrade status --upgrade-dir /srv/validator/manual --json
```

Only if rollback is necessary, restore the same target.

```bash
neo-node upgrade rollback --upgrade-dir /srv/validator/manual --install-path /srv/validator/bin/neo-node
```

---

<a id="failed-swap"></a>

## Host recovery after a failed swap

The Web console and Agent run in the serving child. If the child stays down, use the host. While online, the console's **Rollback candidate** and the `rollback_available` flag from `neo_get_upgrade_status` only indicate whether a backup file exists with a different recorded digest from the active binary. They do not verify the bytes, installation target or free space. After a successful rollback the flag can be false even though the backup remains.

1. **Identify the failed process.** Check the unit and supervisor journal before restarting. This example uses the generated user unit for `lab`. For a system unit omit `--user` and confirm the unit name. Generated units suppress automatic restart on exit **78**. Check the journal for a failed rollback, a configuration error or exhausted restart attempts. The supervisor returns 78 when its ordinary crash budget runs out or three dBFT timeouts have already triggered child restarts in 15 minutes. Read the original child status and verify the previous signer has stopped before considering another start.

   ```bash
   unit=neo-rs-lab.service
   systemctl --user show "$unit" -p ActiveState -p Result -p ExecMainCode -p ExecMainStatus
   journalctl --user -u "$unit" -n 100 --no-pager
   ```

2. **Stop competing changes.** Pause the rollout. Check quorum before taking a signer offline. Stop the affected unit with `systemctl --user stop "$unit"` and confirm the supervisor and child have exited. Preserve the upgrade directory, signing records and data. Use a separate, verified, compatible CLI if the installed binary cannot run. Adjust these example paths to match the recovery CLI, the service's original upgrade directory and its actual executable.

   ```bash
   tool="$HOME/neo-recovery/neo-node"
   dir="$HOME/neo-lab/upgrades"
   target="$HOME/.local/bin/neo-node"
   "$tool" upgrade status --upgrade-dir "$dir" --json
   df -h "$dir" "$(dirname "$target")"
   ```

3. **Decide whether to roll back.** Compare `state.active_binary`, `state.previous_binary`, their recorded SHA-256 digests and the files on disk. Check storage compatibility and free space on both paths. If the old binary is already installed, address its startup error first. Check `staged_plan` before proceeding. A successful manual rollback clears that plan. If the backup and target are correct and recovery is needed, run the following as the installation owner.

   ```bash
   "$tool" upgrade rollback --upgrade-dir "$dir" --install-path "$target" &&
     "$tool" upgrade status --upgrade-dir "$dir" --json
   ```

4. **Confirm recovery.** On error, leave the unit stopped and inspect the files and journal again. After verifying the installation and remaining plans, start the original unit with `systemctl --user start "$unit"`. Check the running version, health port's `/readyz`, advancing block height and role readiness before resuming traffic or upgrading another node.

---

## Consensus validator upgrade checklist

- A four-seat network needs three signatures. A seven-seat network needs five. Stop a rollout if any existing outage would leave fewer than the required signers. Follow [dBFT](https://developers.neo.org/docs/n3/foundation/consensus/dbft) and the network's activation schedule. Use a staged plan early enough to be operational **before** the applicable hard fork.
- Preserve the signing journal and the dBFT recovery database separately. The `NCON` record encodes the consensus context. It cannot replace the signer's double-sign history. An outgoing Commit requires a durable, matching recovery record. If persistence fails for a finalized block, the node retries that same record with backoff while the height and view remain current.
- The local `.lease` lock permits restart on the same path after the old process exits and a valid journal can be replayed. It cannot fence a second path, machine or legacy binary. An incompatible or unknown `.lock`, a missing initialized journal or an active owner requires investigation. Preserve both the journal and any marker files. Never delete a lock in a startup script or copy a live lease to another host. See [offline recovery](DEPLOYMENT.md#restore-from-backup).
- Never run two validator processes with the same consensus signing key simultaneously (disable any external auto-restart watchdog before switching hosts).
- To prepare before maintenance, use a future [scheduled height](#scheduled) or an [unwatched manual directory](#manual). Stagger the validators. For a manual restart, wait for a committed block outside your primary proposal slot. Verify `getversion`, `getblockcount` and `getconnectioncount` on return and confirm consensus participation before moving on.
