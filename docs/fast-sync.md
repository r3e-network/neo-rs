# NCSP and data-package fast sync

`neo-node` can bootstrap from a local package or download one before P2P starts.
Choose the history you need **before the first boot**. The examples use a build
with MDBX support and `neo-node` on `PATH`.

## Choose a source

| Need | Bootstrap | What remains available |
| --- | --- | --- |
| Current N3 state for a full node, RPC endpoint or validator | Signed compact [NCSP v3](ncsp-v3.md), or the eligible MainNet default below | State at the cutoff, a traceable ledger window and older transaction hashes with heights. Original witnesses and bodies can be missing. |
| Recent receipts and transfers from local execution | v3 with a cutoff below the tip and the required plugins enabled during import | Full blocks after the cutoff are executed locally. Retention settings can shorten the result. |
| Existing receipt, token or persistent StateReads indexes | [Indexed NCSP v4](#restore-role-indexes-with-ncsp-v4) from a trusted operator | Only the source's retained data for the target's enabled services. No reconstruction of missing history. |
| Historical state proofs or independently executed history from genesis | Run `archive` from genesis, or restore a compatible full-state v4 archive when operator-attested history is acceptable | A pruned source cannot supply discarded trie nodes. Enabling `full_state` later does not recover them. |

For a genesis replay, start with empty chain **and** index stores, disable fast
sync and omit all package and NeoFS import options. Enable the required plugins
before replay. The `archive` and `dev` roles default to `auto = false`. A fresh
`exchange` node normally qualifies for automatic bootstrap. Its readiness
checks can pass even when receipts from before the cutoff are absent.

## Fresh storage

```bash
neo-node --network mainnet --role full --storage ./data/mainnet
```

With `[fast_sync] auto = true`, fast sync runs on MainNet or TestNet when
the persistent storage directory is missing or empty. A local `--import-acc`
or `--import-ncsp` takes precedence. Selecting NeoFS archive sync, using
the memory backend, or passing
`--no-fast-sync` disables the automatic download. A local NCSP still needs
independent RPC evidence.

Run `--check-config` with the same profile before the first start. It leaves
the RPC wallet directory and file log unopened. Writable `--check-storage`
and `--check-all` probes can create the directory but leave a fresh store
empty. Keep live logs outside the ledger. An existing `wallets/` or a log
inside the store disables automatic selection. Preserve these files and
choose a separate, empty destination for a new restore.

| Effective source | Selection |
| --- | --- |
| MainNet default | Signed NCSP catalog `https://pub-7f54f8494e324512bd06c0d9fa3d86b8.r2.dev/config.json` |
| TestNet default | NGD block archive catalog `https://sync.ngd.network/config.json` |
| `--fast-sync-url` or `[fast_sync] url` | Requests a JSON catalog or direct package on each launch. [Installed v4 snapshots can resume locally](#what-happens-on-boot). |
| `[fast_sync] source_url` | Selects the source when `url` is unset. By itself it does not request a download on every launch. |

An explicit NGD selection uses the same strict block importer as a local
`.acc` or ZIP. A MainNet replay from genesis has stopped at H5,209.
Use a verified NCSP package matching the role for production. To compare
historical execution across H5,209 with trusted C# roots, use the
[offline campaign](https://github.com/r3e-network/neo-rs/blob/v1.3.1/docs/PROTOCOL_CONSISTENCY.md#mainnet-acc-imports).
To generate an indexed NCSP v4 source from genesis, the separate
[offline builder](https://github.com/r3e-network/neo-rs/blob/v1.3.1/tools/state-root-diff/README.md#indexed-source)
requires a pinned block archive and complete reference roots and receipts.
It uses a pruned state trie.

On fresh storage, the first command downloads the entire selected MainNet
archive but imports only through H100. For a local file, use the
[bounded replay example](CLI_USAGE.md#stop-a-mainnet-replay-at-a-chosen-height).
The second command requests the TestNet default. Run each in its own
working directory.

```bash
NEO_IMPORT_STOP_HEIGHT=100 neo-node --network mainnet --backend mdbx --storage ./data/mainnet-prefix \
  --fast-sync --fast-sync-url https://sync.ngd.network/config.json --import-only
neo-node --network testnet --storage ./data/testnet --fast-sync
```

`--fast-sync`, `NEO_FAST_SYNC=true` and `[fast_sync] enabled = true` request an
explicit download even when `auto = false`. To keep the automatic policy, use
the following defaults and leave `url` unset.

```toml
[fast_sync]
enabled = false
auto = true
# source_url = "https://sync.ngd.network/config.json"
# cache_dir = "./data/bootstrap"
# keep_package = false
```

### Single MainNet v2 exception

The default signed MainNet catalog can select exactly one legacy v2 package.
Leave both `url` and `source_url` unset, use the built-in publisher key and
leave index trust off. The node checks `config.json.sig`, the exact package
entry `mainnet/mainnet-15929943.ncsp` on that same published host, the
package's `.sig` and the pinned values below.

| Property | Required value |
| --- | --- |
| Start and end | `0` and `15929943` |
| Package length | `320348807` bytes |
| SHA-256 | `a6d0262e7c3fd3a2915788015589b8cb00d9506c8b3e818033c2b9ffa674facf` |

This checkpoint has no holder hints or replay tail. It still requires the
independent state-root and block-hash checks. Supplying even the same catalog
URL explicitly, using a mirror, or importing the file locally cannot select
this exception. Other v2 files and all v1 containers are rejected.

## Observe sync progress

在节点终端看 `neo::sync` 日志，或者在同一台主机的第二个终端运行以下命令。把 `./data/mainnet` 换成正在同步的节点使用的存储目录。查询只读最后一份样本，不打开数据库，不需要钱包、RPC、Web 或 Agent。

```sh
neo-node sync-status --storage ./data/mainnet
neo-node sync-status --storage ./data/mainnet --json
neo-node sync-status --storage ./data/mainnet --follow
```

加 `--follow` 可持续显示新样本和过期状态变化，按 Ctrl+C 只结束查看。加 `--follow --json` 可逐行读取 JSON。持续查看不会因为一次导入完成就退出，之后还能看到 P2P 追块。节点正常关闭后，`stopped` 和高度表示停止时最后一次提交。查看命令保持运行，使用同一目录重启后会继续更新。进程突然中断可能只留下最后一次运行样本，请结合过期标记和进程状态判断。若提示 `timestamp ahead of local clock`，先核对系统时钟。`over 30s old` 表示上次样本距今超过 30 秒。

下载到 100% 后还需要验包、恢复数据、核对状态根、回放尾部区块和追赶同伴。节点只显示当前路径实际执行的步骤。百分比和剩余时间只属于当前阶段。若连续 15 秒计数未变，先看阶段和节点日志。等待参考节点、写入磁盘或重建状态树可能耗时，单次读数不足以判断卡死。共识节点恢复签名前，还要单独核对就绪检查、当选状态和签名服务。

如果 `resolving` 阶段显示 `failed`，先检查启动错误中的来源域名和具体原因。默认主网使用签名 NCSP 目录，测试网使用 NGD。若提示 `resolved to disallowed IP`，请核对本机 DNS 和代理配置。下载地址解析到受限网段时，节点会停止请求。也可以使用符合本机信任策略的[本地快照](#stage-a-cold-replacement)，恢复时仍要核对参考节点。

### Reading the last sample

Use a second terminal and supply the same storage directory as the writer.
The command reads `.neo-rs-sync.json` and normally exits. It works while
the node holds the database lock. A missing sample is an error for a
one-shot read. Add `--follow` to wait for the first sample in an existing
directory and poll once per second. With `--follow --json` each new
observation or staleness change produces one JSON line. A short phase
can pass between polls. Press Ctrl+C to end the viewer. The file is a
best-effort observation. On clean shutdown the node publishes a final
`p2p` sample with `state=stopped`, `phase=stopped` and the committed height
in `done`. This clears the target, rate and ETA. Startup errors after the
peer session starts mark the last phase `failed`. Offline imports and
staging still report `completed` on success. A restart replaces the sample
once the new writer publishes. A crash may leave the last running sample.
A sample older than 30 seconds or dated in the future has `stale=true`
and no rate or ETA. If `sample_age_seconds` is `null` the timestamp is ahead
of the reader's clock. Otherwise the age is the elapsed number of wall-clock
seconds at the time of the observation. Check the process and its logs before
intervening.

| Field in `neo-rs.sync.progress.v1` | Meaning |
| --- | --- |
| `network`, `kind`, `phase`, `state` | Network magic, current method, current step and its outcome. A completed import can be followed by P2P catch-up. The local viewer can also show a stopped session. |
| `unit`, `done`, `total`, `percent` | Bytes, rows or blocks in this step. A missing total leaves the percentage unknown. A scan count or downloaded file size cannot establish a committed height. |
| `download` | Last observed transfer counts in bytes when available. Range downloads count written data and exclude preallocated holes. |
| `target_height` | A package height or the best observed peer or header estimate for catch-up. The estimate can change. |
| `elapsed_seconds`, `rate_per_second`, `eta_seconds` | Time spent in this step and estimates for this step alone. Early or idle samples may lack estimates. |
| `unchanged_seconds` | Present after 15 seconds without a counter change during unfinished measured work. A resumed counter needs new samples to estimate speed. |
| `updated_at_unix` | Producer timestamp. The local command adds `stale` and `sample_age_seconds`. Reading the file does not refresh it. |

The method can change from `fast_sync` to `ncsp_v2`, `ncsp_v3`,
`ncsp_v4` or `acc` as the archive is identified. A ZIP can have an
extraction phase. NeoFS block replay uses `neofs`. State-only imports
use `state_bundle`, `neofs_snapshot` or `state_sidecar`. One-shot state
tools print their steps to stderr. During `ncsp stage` watch stderr
for preflight, then query the target directory once the writer owns it.

For `p2p`, `done` is the local committed height. `catching_up` means a
higher target has been observed. `connecting` means there is no confirmed
peer connection and no higher known target. `following` means peers are
connected and no higher target is known. Neither is proof of finality,
complete index history or validator eligibility.

With [`--web`](admin-console.md#enabling), the startup console shows
progress after login and switches to the dashboard on the same listener.
With [`--agent`](AGENT_GUIDE.md), query `neo_get_sync_status` once the
normal Agent listener starts. Use `sync-status` during the earlier stages.
A progress sample cannot authorize a restore or replace `snapshot_history`.

## Signature and RPC checks

For NCSP, keep `chain.ncsp.sig` beside `chain.ncsp`. The package operator
attests to the file bytes. Obtain the operator's public key independently
using the [signing guide](ncsp-signing.md). MainNet's default compact download
uses its published key and built-in reference RPC list without extra settings.

Production imports query `getstateroot(H)` and `getblockhash(H)` at the
package tip. Every configured endpoint must agree on the root and block hash,
and by default at least one must return a StateValidator witness.
[An independently approved v4 checkpoint](#recover-without-a-statevalidator-witness)
is the only mode that accepts a missing tip witness. A v3 cutoff below
the tip without a stored witness needs the same checks at **its own height**.
A distinct tip witness cannot substitute for it. An optional
`--trusted-state-root HEIGHT:ROOT` adds a tip pin and leaves RPC verification
in force. When `[fast_sync] trusted_state_root` and the effective CLI pin
(including `NEO_TRUSTED_STATE_ROOT`) are both set, they must name the same
height and root. Update or remove a stale profile pin before changing the
approved checkpoint.

Use `NEO_NCSP_STATE_ROOT_RPC` for a comma-separated list of independent
RPCs on the package network. The fallback is `NEO_REFERENCE_ROOTS_RPC` and
then the built-in MainNet list for ordinary imports. With a local policy,
only MainNet `state_validator` mode permits that built-in fallback.
Configure the correct network explicitly for other chains. The reference
nodes must serve the requested heights. Even `--import-only` performs
these requests.

## Restore role indexes with NCSP v4

This example moves one MainNet exchange node to a fresh instance. Run the
source and destination steps in **different working directories**. Each has
its own `exchange.toml` and a private, single-line `./secrets/rpc.pass`.
The commands assume the same RPC user on both systems. Match each instance's
actual credentials and paths. Normal export and import validate the exchange
profile. To prepare a replacement before provisioning service credentials,
use [cold staging](#stage-a-cold-replacement) instead of the destination import.

### Source

Before stopping a node built from a compact snapshot, check
`snapshot_history.compact_through` in authenticated `GET /api/roles`
with `--web` or `neo_get_node_status` with `--agent`. A retained ledger
that starts above height 1 needs a recorded compact cutoff. If the export
reports `unknown compact ledger provenance`, waiting for new blocks cannot
restore the missing record. Use a complete source, or import a trusted
compact package with the current node into new ledger and plugin directories.
Keep the old stores intact until the replacement has been checked.
Older v4 records may lack `source.indexes` even when the compact cutoff is
present. Missing source digests alone do not cause this rejection.

1. Stop the source cleanly after the ledger and enabled indexes reach the
   same committed tip above genesis. Reuse its normal network, profile,
   working directory, plugin root and any `--storage` override. Relative
   plugin stores live under `NEO_PLUGINS_DIR` (default `data/Plugins`) in
   per-plugin subdirectories. Changing `--storage` alone leaves them there.
2. Export with StateService enabled and a persisted root at the tip.
   Use the **actual** index settings that produced those stores. Omit v3
   range, window, cutoff and tracker-store export options.
3. Sign the finished file with a separate operator key. The example assumes
   the [encrypted key and password file](ncsp-signing.md) already exist
   on the signing host.

```bash
neo-node --network mainnet --config ./exchange.toml \
  --rpc-user exchange-custody --rpc-pass-file ./secrets/rpc.pass \
  --export-ncsp ./exchange.ncsp --export-ncsp-indexes
neo-node ncsp sign --package ./exchange.ncsp \
  --key ./keys/ncsp-signer.json --password-file ./keys/ncsp-signer.pass
```

Transfer `exchange.ncsp` and `exchange.ncsp.sig`. If you require SP1,
also stage the approved proof files. On the recipient,
obtain the trusted operator key as `operator.pub` through an independent
channel. Keep the signing key and password on the signing host.

Before import, [inspect the signed v4 package offline](NCSP_INDEX_PROOFS.md)
to compare its logical ID and section digests. Separate SP1 tools can check
contract state in one frame or [by subtree](NCSP_INDEX_PROOFS.md#verify-larger-checkpoints-by-subtree).
Neither check establishes receipt history.

### Destination

Generate a profile only if this instance has none. Check paths, network,
retention and tracker options against the source before importing.
`--show-role` previews effective settings. It cannot verify history coverage.
The commands below assume no extra receiver policy. For [required history](#require-history-at-installation),
keep index trust and the approved file pin in the profile for all steps,
including configuration checks and later starts.

```bash
neo-node init --role exchange --output ./exchange.toml
neo-node --network mainnet --config ./exchange.toml --show-role
neo-node --network mainnet --config ./exchange.toml \
  --rpc-user exchange-custody --rpc-pass-file ./secrets/rpc.pass --check-config
```

Use a fresh destination, including all configured index paths. The example
assumes an independent MainNet reference node is reachable on loopback port
`30332`. Substitute your own reference endpoint. Set the variables in the
import process's shell and check each command succeeds before proceeding.

```bash
export NEO_NCSP_ML_DSA_PUBKEY="$(cat ./operator.pub)"
export NEO_NCSP_STATE_ROOT_RPC="http://127.0.0.1:30332"
neo-node ncsp inspect --package ./exchange.ncsp \
  --network mainnet --config ./exchange.toml --role exchange
```

The [recipient check](NCSP_INDEX_PROOFS.md#check-a-receiving-role)
compares index and retention settings before writing to storage. Review
`target.package_compatible` and `target.in_memory`. Without explicit
target options the same command produces a source-only report.
Check the reported network, height, block hash, state root and retained
history against the intended checkpoint. To import exactly the reviewed
file, enter its approved `package_sha256` below. Use the same Bash shell.

```bash
read -r -p 'Approved package_sha256 (64 hex digits) ' package_sha256
neo-node --network mainnet --config ./exchange.toml \
  --rpc-user exchange-custody --rpc-pass-file ./secrets/rpc.pass \
  --import-ncsp ./exchange.ncsp --trust-ncsp-indexes --import-only \
  --ncsp-package-sha256 "$package_sha256"
```

A v4 import requires both the explicit public key and index authorization.
It verifies the signed file, network, genesis, external tip, witnesses, local
state root and configured index checks. The operator attests to historical
receipts and transfers. There is no zero-knowledge proof of execution or
completeness. The node does not replay the entire history to verify them.
An indexed import cannot fall back to v3, v2, ACC or a NeoFS block archive.

After a successful one-shot import, start the node with its ordinary settings.
Remove the fixed package path or URL before using a service, `--supervise` or
`--autoupgrade`. Use the same working directory and stores on every restart.

```bash
neo-node --network mainnet --config ./exchange.toml \
  --rpc-user exchange-custody --rpc-pass-file ./secrets/rpc.pass
```

### Pin the approved v4 file

The file pin is optional for ordinary local imports and explicit v4 downloads.
Cold staging, a local policy and [required history](#require-history-at-installation)
each require a pin.
To keep checking the recorded source on restart,
set `trust_indexes = true` and `package_sha256 = "…"` in `[fast_sync]`.
Replace the ellipsis with exactly 64 hex digits, without `0x` or spaces.
A CLI value must match the profile. The pin does not enable downloads,
authorize indexes or run a proof.

On a fresh store, supply `--import-ncsp PATH`, `--fast-sync-url URL` or
`--fast-sync` with a configured `source_url` for your v4 package or catalog.
The built-in catalogs cannot bootstrap a pinned file. After import, even
`--no-fast-sync` checks the pin against `snapshot_history.source.package_sha256`
on the local chain. This works after further P2P blocks and for a private
network restored from a local file. The original file need not stay on disk.

| Failure | What to check |
| --- | --- |
| CLI pin conflicts with the profile | Check the service arguments and profile together. Neither value takes precedence. |
| Package SHA-256 does not match the required file | Compare the reviewed `package_sha256` with the actual package. Recompression can change it while preserving the logical `snapshot_id`. |
| Installed SHA-256 is missing or mismatched | Check the network, working directory, data path and original inspection report. Use fresh stores to install a different checkpoint. |

### Require history at installation

Use `[fast_sync.require_history]` on a v4 **receiver** to reject a package
that starts too late for your workload. Each requested range includes its
first height and runs through the original snapshot height `H`. Earlier
coverage is acceptable. Omit the table to keep the normal role checks.

For example, suppose `H = 120000`, `compact_through = 100000` and
ApplicationLogs retains 10,000 blocks. Put this table after all ordinary
`[fast_sync]` settings. Keep only the ranges you need.

```toml
[fast_sync.require_history]
ledger_from = 90000
transactions_from = 100001
application_logs_from = 110001
# state_reads_from = 115001  # Enable only with persistent StateReads.
```

| Optional start | Required coverage through `H` |
| --- | --- |
| `ledger_from` | Continuous block headers and transaction references. Compact blocks can count. |
| `transactions_from` | Full, noncompact transaction records. The start must be strictly after `compact_through` if present. This check does not replay transactions. |
| `application_logs_from` | Enable local ApplicationLogs. The earliest checkable start is the later of the first block after the compact cutoff and the first retained non-genesis block. In this example `110000` is too early. |
| `state_reads_from` | Enable persistent StateReads. The final uninterrupted run in `history.state_reads.coverage` must start at or before the requested height. Earlier disconnected intervals cannot fill gaps. |

Set at least one field. All are unsigned 32-bit heights at most `H`.
Only `state_reads_from` accepts zero. Supply `trust_indexes = true` and
`package_sha256` under `[fast_sync]` or use the equivalent import flags.
For [offline inspection](NCSP_INDEX_PROOFS.md#check-a-receiving-role),
use `--trust-ncsp-indexes --expect-sha256 HEX` if the profile omits both.
Inspection checks package coverage against the request. The importer checks
the transaction and log records against the restored blocks.

Restarts check the original installation receipt, even after the node advances.
For example, an older receipt missing `application_logs.verified_from`
cannot satisfy `application_logs_from`. These requirements do not extend
retention or guarantee complete token transfer history. Check current plugin
settings and representative queries before switching traffic.

### Stage a cold replacement

`neo-node ncsp stage` restores a signed **local v4** package into fresh,
writable MDBX stores and exits. It opens no listeners, reads no wallet
and starts no signer or local StateValidator voting session. It contacts reference
RPCs. Use `ncsp inspect` for an offline check without installing anything.

Run from the replacement's future working directory. This MainNet example
uses a prepared `consensus.toml`, `chain.ncsp`, its adjacent `chain.ncsp.sig`
and the independently approved `operator.pub`. In Bash, set `PACKAGE_SHA256`
to the approved file digest and `REF_RPC` to an independent reference RPC
that supplies a valid StateValidator witness at the checkpoint.

```bash
export NEO_NCSP_ML_DSA_PUBKEY="$(cat ./operator.pub)"
export NEO_NCSP_STATE_ROOT_RPC="${REF_RPC:?}"
target=(--network mainnet --role consensus --config ./consensus.toml
        --backend mdbx --storage ./data/replacement)
accept=(--trust-ncsp-indexes --ncsp-package-sha256 "${PACKAGE_SHA256:?}")
neo-node ncsp stage --package ./chain.ncsp "${target[@]}" "${accept[@]}"
```

The default check and a `state_validator` policy both require the witness.
If it is absent, follow the [independent checkpoint procedure](#recover-without-a-statevalidator-witness)
**before** staging. Only `pinned_checkpoint` permits this, with an approved
block hash and state root and at least two distinct reference hosts.

- Pass the receiving profile and network explicitly. For a private chain,
  use its actual genesis configuration and omit `--network`. The role must
  agree with the profile. `--storage` overrides the ledger path only.
- Mix CLI and `[fast_sync]` settings as needed. For example, with
  `trust_indexes = true` in TOML you can omit `--trust-ncsp-indexes` and
  pass the pin on the command line. A policy also requires `ncsp_policy` and
  `trusted_state_root` or their CLI equivalents. Duplicate pins, policy paths
  and roots must agree. Staging leaves the TOML unchanged. `inspect` and
  `stage` use explicit options and TOML for the receiver. A normal startup
  can also use `NEO_TRUSTED_STATE_ROOT` and other node variables. Clear
  stale overrides before checking the replacement service.
- Resolve relative arguments, ledger and policy paths from the working
  directory. Relative plugin stores use their own directories under
  `NEO_PLUGINS_DIR` (default `data/Plugins`). Relative proof paths inside
  the policy start at the policy file's directory.

Save the one-line `neo-rs.ncsp.stage.v1` JSON receipt on success. Check
`role`, `network`, `height`, `local_root_index` (equal to `height`) and
`history.source.package_sha256`. With a policy, check `history.source.assurance`.
`validated_root_index` can be lower or null without a verified witness at
the tip. `signing_started` and `listeners_started` are both false. The
receipt records installation only. Check [retained history](#match-role-and-history)
separately before relying on transaction receipts.

Both staging and a running node take an OS lock on `.neo-rs-writer.lock`
in the ledger directory and each enabled ApplicationLogs, TokensTracker
and StateReads directory. The lock coordinates processes that honor it.
On `database is already in use`, check for reused paths and identify the
writer before stopping it.
**Leave the lock files in place.** The OS releases locks even after a crash.
For a marked interruption, [retry with the same stores](#what-happens-on-boot).
A completed ledger cannot be staged again.

Before activating a signing replacement, isolate the previous signer and
disable its automatic restarts. Preserve the latest signing watermarks and
dBFT recovery files separately. A local database lock cannot prevent another
host from signing. Run the normal node command with the same `target` and
`accept` arguments, working directory and plugin paths, the actual role
credentials and `--check-config`. Only after that succeeds, start without
`--check-config`. Omit `ncsp stage` and `--package` from both commands.

### Recover without a StateValidator witness

A Neo committee signature is never requested. The normal check uses a
StateValidator witness. When a reference RPC is stale or unavailable,
retry with a healthy independent node. If no witness exists for the
required height, use the following procedure only for a signed **v4** file
and a checkpoint you can authenticate independently.

1. From your own verified replay or another independently trusted source,
   obtain the network, genesis, height, block hash and state root for the
   **same block**. Compare against the intended deployment. Separately
   approve the operator public key and the exact file SHA-256. A hash copied
   out of the candidate package alone supplies no independent evidence.
2. Choose at least two independently operated reference RPCs for this network.
   Set `NEO_NCSP_STATE_ROOT_RPC` explicitly. The fallback
   `NEO_REFERENCE_ROOTS_RPC` is accepted. Every endpoint must agree on
   both the block hash and state root. Ports, paths and aliases on a single
   machine do not provide operator independence. The node counts normalized
   hosts and cannot determine common ownership.
3. Use a trusted receiver profile and fresh data directories. For an exchange,
   also [compare the receipt and token indexes](NCSP_INDEX_PROOFS.md#compare-independently-replayed-indexes)
   against an independent replay with the same plugins and retention.
   For a consensus-only node, omit index arguments you do not require.

The following Bash example continues the exchange setup with an
independently obtained `operator.pub`. Use RPC display order with `0x` for
block and root hashes. Use 64 hexadecimal digits without a prefix for SHA-256.
Create a new local policy in an administrator-controlled directory.
Keep the downloaded archive outside that directory. Use a receiver profile
without an existing `ncsp_policy` and omit `--ncsp-policy` when generating
a new policy.

```bash
set -euo pipefail
export NEO_NCSP_ML_DSA_PUBKEY="$(cat ./operator.pub)"
export NEO_NCSP_STATE_ROOT_RPC="${RPC_A:?},${RPC_B:?}"
target=(--network mainnet --role exchange --config ./exchange.toml)
root="${HEIGHT:?}:${STATE_ROOT:?}"
neo-node ncsp inspect --package ./exchange.ncsp "${target[@]}" \
  --trust-ncsp-indexes \
  --trusted-state-root "$root" --expect-block-hash "${BLOCK_HASH:?}" \
  --expect-sha256 "${PACKAGE_SHA256:?}" \
  --expect-index "application_logs=${LOGS_SHA256:?}" \
  --expect-index "tokens_tracker=${TOKENS_SHA256:?}" \
  --write-checkpoint-policy ./approved.json

accept=(--trust-ncsp-indexes --ncsp-package-sha256 "$PACKAGE_SHA256"
        --trusted-state-root "$root" --ncsp-policy ./approved.json)
```

Choose **one** installation method in the same shell. For a cold replacement
with the destination ledger path in `exchange.toml`, run the following.

```bash
neo-node ncsp stage --package ./exchange.ncsp "${target[@]}" "${accept[@]}"
```

For an ordinary import with the exchange credentials in place, use this instead.

```bash
rpc=(--rpc-user exchange-custody --rpc-pass-file ./secrets/rpc.pass)
neo-node "${target[@]}" "${rpc[@]}" "${accept[@]}" --check-config
neo-node "${target[@]}" "${rpc[@]}" "${accept[@]}" \
  --import-ncsp ./exchange.ncsp --import-only
```

`--write-checkpoint-policy` creates a `pinned_checkpoint` policy **without
an SP1 requirement**. It refuses to replace an existing file. A missing
StateValidator witness is permitted only by this explicit policy mode.
An invalid witness still fails. The operator signature, local checkpoint,
required RPCs, consensus header, rebuilt state root, ledger, role and
index checks all remain mandatory. For a proof requirement, create a
[proof-backed policy](NCSP_INDEX_PROOFS.md#require-proof-verification-at-import)
instead. A proof does not identify the canonical checkpoint.

After cold staging, provision the credentials, define `rpc` as above and run
the `--check-config` command before activation. For repeated starts, retain
the same `target`, `rpc` and `accept` arguments
or their profile equivalents. Remove the import path and `--import-only`.

```bash
neo-node "${target[@]}" "${rpc[@]}" "${accept[@]}" --no-fast-sync
```

Check `getstateheight` and [import evidence](admin-console.md#ncsp-import-history)
before enabling traffic. `localrootindex` can reach the imported height
while `validatedrootindex` is null or lower. The latter advances only on
a verified StateValidator record. A signed earlier record used for recovery
must match its local root and pass verification at its own height. The
receiver never uses the sender's validation cursor as evidence.

For [a managed service](SYSTEM_INTEGRATION.md#ncsp-service-policy), keep
the policy readable at every start. The node checks the recorded import
against it even after advancing past the checkpoint. A matching installation
does not need the package, proof, verifier or reference RPCs for that check.
An older installation with no corresponding evidence cannot acquire it by
adding a policy on restart. Keep a backup before upgrading because older
binaries can reject the extended local metadata.

### Match role and history

| Destination | Source and destination checks |
| --- | --- |
| `exchange` | Require ApplicationLogs and at least NEP-17. Default profiles also request NEP-11 and transfer history. Match log retention, tracker retention and the per-account cap. Each requested standard and transfer history must exist on the source. |
| `archive` | Use matching archive profiles with both token standards and transfer history. A full-state v4 destination requires a full-state source with no compact cutoff, roots from genesis through the tip and the referenced trie nodes. |
| `full`, `rpc` or a signing node | Restore the chain and only the enabled plugins. Extra sections are checked but skipped for disabled services. A pruned target rebuilds its current trie. Keep local signing identities and role prerequisites separate from the package. |
| Any profile with StateReads | Enable persistent StateReads on both sides with matching retention. A historical trace can be absent even if a store is present. |

For example, an archive using the standard MainNet archive profile and
default plugin paths can follow the same signing and trust procedure.
Run the export on the stopped source and the import in the destination's
fresh working directory after transferring the signed package. Set the
two environment variables in the destination example above.

```bash
# Source
neo-node --network mainnet --role archive --storage ./data/archive \
  --export-ncsp ./archive.ncsp --export-ncsp-indexes
# Destination, after signing, transfer and key verification
neo-node --network mainnet --role archive --storage ./data/archive \
  --import-ncsp ./archive.ncsp --trust-ncsp-indexes --import-only
```

An export with ApplicationLogs requires real receipts through the tip in
the retained execution range. With a recorded cutoff, a zero-tail import has an
unexecuted log anchor at its cutoff. Wait for later blocks with real receipts
before attempting that indexed export. Any earlier compact cutoff, missing
holder hints, retention limits and transfer caps still apply after re-export.
After normal startup, authenticated `GET /api/roles` with `--web` or
`neo_get_node_status` with `--agent` can show `snapshot_history`.
`compact_through` marks an inclusive compact cutoff. The record describes
the import. Current coverage can change with retention. An absent record
means unknown.
Check known transactions and account history before routing clients to the
new node. See [exchange deployment](EXCHANGE_DEPLOYMENT.md).

NCSP excludes wallet files, private keys, local consensus signing watermarks,
dBFT recovery files and NeoFS storage-node objects. For `consensus` or a
signing `candidate`, preserve the node's own signer and recovery state.
Restoring chain history alone does not authorize signing.
`--role neofs` manages a separate storage runtime. See
[node roles](NODE_ROLES.md) for role-specific prerequisites.

## What happens on boot

On MainNet or TestNet, an ordinary start with a JSON catalog and
`trust_indexes = true` can skip the catalog entirely. The node must find
a completed v4 import with `snapshot_history.source` bound to its local
chain and a consistent ledger tip. P2P handles newer blocks. No operator
key is needed for that local check. If supplied, the key and trusted root
must match the original checkpoint, even after the chain advances.

First bootstrap, `--import-only` and older records without `source` still
require the explicit operator key to consult the indexed catalog. A
[file pin](#pin-the-approved-v4-file) rejects a missing source on a
nonempty ledger. Without that pin, a catalog ahead of a completed ledger
cannot replace it. Remove the download request and catch up over P2P.

For an interrupted restore, repeat the original `ncsp stage` command or
explicit import (`--import-ncsp PATH` or `--fast-sync`) with the original
source and trust settings. Keep the same network, data directory, plugin
configuration and databases. Current markers bind the original primary and index
databases. Copying files back to the same paths can change their identities.
Legacy one-byte markers lack that binding and require empty plugin stores.
An ACC import cannot complete a marked restore. A fresh primary
also refuses populated indexes before writing genesis, even when they are
optional for the role. Preserve the original databases for investigation
if an identity or watermark check fails.

1. Catalog mode reads `n3mainnet` or `n3testnet`. The legacy N2 `mainnet`
   entry is ignored. A direct package URL skips the catalog.
2. If the local height has reached the catalog tip, the download is skipped.
   Otherwise the node selects a usable increment with the largest
   `start <= local height < end` or the full package. ACC skips already
   committed blocks. With index trust, both the full entry and the selected
   package must start at zero. The same explicit operator key must verify
   the catalog and the v4 file. NCSP requires a fresh ledger or a marked
   interrupted import. Continue a lagging chain over P2P with `--no-fast-sync`.
3. The downloader supports resumable HTTP ranges, up to five attempts per
   segment and up to ten single-stream attempts. Downloads are capped at
   64 GiB. For larger packages, stage the file and signature locally.
   Catalog checks prefer SHA-256 and fall back to MD5. An archive checksum
   detects corruption. NCSP additionally verifies the operator signature.
4. The importer reads one package. Unless `keep_package = true`, the node
   removes the cached package after successful import. Without `--import-only`,
   normal P2P synchronization follows.

## Acceleration measures (automatic)

An indexed v4 policy with expected index digests checks them before any
restore writes. The index-only pass measures the signed bytes and checks
chain frame boundaries. The importer decodes primary records once during
restore. An SP1 requirement adds a complete preflight decode to derive the
proof input. Both paths check the complete signed digest again on restore.

The ACC importer uses the following settings. Explicit operator settings
take precedence.

| Setting | Fast-sync default | Override |
|---------|-------------------|----------|
| `NEO_IMPORT_EMPTY_BATCH_SIZE` | `2048` for `.acc` | 0 or 1 disables batching. Larger values are capped at 4096. |
| `NEO_IMPORT_FLUSH_INTERVAL` | `1000000` blocks between periodic durable MDBX checkpoints | Set a positive integer. A completed import also flushes at its final boundary. |
| `NEO_IMPORT_STOP_HEIGHT` | Unset | Inclusive `.acc` height in the range 0–4294967295. An invalid value fails the import. |

Use `--import-only` for a bounded `.acc` replay. Later P2P synchronization
does not use the import limit. Neither NCSP nor NeoFS is an `.acc` stream.

## Cache and source selection

`[fast_sync] cache_dir` defaults to `./data/bootstrap`. Catalog downloads use
the preferred digest as the filename stem. A receiver SHA-256 pin takes
precedence for both catalog and direct URLs, including a mirror that
rotates a package at a stable URL. Any applicable source checksum still
has to match. A complete fresh SHA-256 mismatch fails without repeating
the same download ten times.

Partial transfers may leave `.part` and `.part.meta` files for resumption.
Keeping the same source and segment size lets a restart with
`--fast-sync-connections 1` fill only the missing segments when the
server supports ranges. A partial HTTP response counts against the full
size reported in `Content-Range`. A full response restarts the counter at
zero. If the origin gives no total for a range, the node requests the
whole package. Use `--fast-sync-keep-package`
or `keep_package = true` to retain a successful download. A cached NCSP still
requires the signature and independent RPC checks. If the catalog has no
usable package for the local height, that request fails.

## API reference

| Surface | Role |
| --- | --- |
| `[fast_sync] auto` | Fresh-storage automatic bootstrap, normally `true`. |
| `[fast_sync] source_url` | Source for eligible bootstraps when `url` is unset. |
| `[fast_sync] url` / `--fast-sync-url` | Explicit package or catalog URL. |
| `--export-ncsp PATH` | Write v3 by default. See [single-store and two-store commands](ncsp-v3.md#operator-commands). |
| `--export-ncsp-indexes` | With `--export-ncsp PATH`, export the source tip and enabled indexes as v4. |
| `[fast_sync] trust_indexes` / `--trust-ncsp-indexes` | Require operator-signed v4 during local import or fast sync. Default `false`. |
| `[fast_sync] package_sha256` / `--ncsp-package-sha256` | [Exact v4 file pin](#pin-the-approved-v4-file). Requires explicit index trust. |
| `[fast_sync.require_history]` | Optional [minimum history through the installed checkpoint](#require-history-at-installation). Requires index trust and the file pin. |
| `[fast_sync] trusted_state_root` / `--trusted-state-root` | Additional tip pin in `HEIGHT:ROOT` form. |
| `NEO_NCSP_ML_DSA_PUBKEY` | Public key in hex. Optional override for v3, mandatory explicit pin for v4. The v2 exception requires the published key. |
| `NEO_NCSP_STATE_ROOT_RPC` | Independent RPC endpoints for the tip and any required cutoff evidence. |

## Tests

The source tests `resolve_download_target_defaults_to_ncsp_on_mainnet_and_honors_explicit_ngd`
and `url_selects_ngd_package_for_acc_and_ngd_hosts` check catalog selection.
`only_the_default_mainnet_catalog_can_select_the_published_cutoff` covers
the legacy exception. `each_anchor_needs_full_agreement_and_a_witness`
checks the agreement and witness requirements.
