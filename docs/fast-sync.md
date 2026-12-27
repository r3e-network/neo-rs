# NCSP and data-package fast sync

`neo-node` can bootstrap a fresh MainNet/TestNet chain from a sync package
instead of requesting every block from peers. Export writes an `.ncsp` file.
Import reads that file, or downloads one and imports it.

## Overview

When the persistent storage directory is missing or empty, MainNet and TestNet start
fast sync automatically. The node selects a catalog, downloads the package
for the local height, verifies it, imports it, and then joins P2P for the
remaining tail.

Catalog selection:

| Condition | Catalog / package |
| --- | --- |
| MainNet, and the operator did not name a catalog or package URL | Signed `NCSP v3` catalog `https://pub-7f54f8494e324512bd06c0d9fa3d86b8.r2.dev/config.json` |
| TestNet, and the operator did not name a catalog or package URL | NGD catalog `https://sync.ngd.network/config.json` |
| `--fast-sync-url`, `[fast_sync] url`, or `[fast_sync] source_url` names the NGD catalog, an NGD host, or an `.acc` / `.acc.zip` package | That NGD package path |
| The operator names any other catalog or package URL | That URL |

An explicit NGD choice always downloads and imports the NGD `.acc` package.
The node does not replace that choice with the signed `NCSP v3` catalog.

## Fresh storage

Automatic bootstrap stays off when any of these is true:

- `--no-fast-sync` or `[fast_sync] auto = false`
- the storage directory already contains chain data
- the node uses the ephemeral `memory` backend
- the operator selected NeoFS archive sync
- the network is not MainNet or TestNet
- `--import-acc` or `--import-ncsp` already names a local package

Explicit fast sync and NeoFS archive sync require a persistent backend and a storage path.

A default MainNet boot with empty storage needs no `--fast-sync` flag and no
trust environment variables. The node fetches `config.json` and
`config.json.sig`, checks the catalog `ML-DSA-65` signature with the
published verifying key, downloads `mainnet/mainnet-<height>.ncsp` and its
`.sig`, checks the package signature, checksum, external `getstateroot(H)` /
`getblockhash(H)` from the built-in MainNet RPC list, committee witness, and
rebuilt MPT, then imports.

`NEO_NCSP_ML_DSA_PUBKEY`, `--trusted-state-root`, and
`NEO_NCSP_STATE_ROOT_RPC` override the published defaults. When the operator
does not pin `HEIGHT:ROOT`, production import uses the matching external RPC
tip as the independent height and root.

The published object set is:

- `config.json` and `config.json.sig`
- `mainnet/mainnet-<height>.ncsp` and `mainnet/mainnet-<height>.ncsp.sig`

The catalog `sha256` and `md5` must match the uploaded compact package. After
upload, a fresh storage directory must be able to download that catalog,
verify the signatures, import the package, and match the public tip state
root.

The current MainNet compact package is height `15929943`, `320348807` bytes,
SHA-256 `a6d0262e7c3fd3a2915788015589b8cb00d9506c8b3e818033c2b9ffa674facf`.

## Manual export and import

```bash
# Single-store NCSP v3 state snapshot (cutoff == tip, zero tail blocks)
neo-node --storage ./data/mainnet --export-ncsp ./chain.ncsp

# Two-store NCSP v3 verifiable stateful package (cutoff state + Section 6 token hints + full tail blocks)
neo-node --storage ./data/mainnet-tip \
  --export-ncsp ./chain-v3.ncsp \
  --export-ncsp-cutoff-storage ./data/mainnet-cutoff \
  --export-ncsp-tokens-storage ./data/mainnet-cutoff/TokensBalanceData_334F454E

# Verify and import NCSP v3
neo-node --storage ./data/fresh --import-ncsp ./chain.ncsp --import-only
```

`--export-ncsp`, `--import-ncsp`, and `--fast-sync` use `NCSP v3` exclusively (legacy `v1`/`v2` headers are rejected).
See [ncsp-v3.md](ncsp-v3.md).

## Enabling it

Per run (env var `NEO_FAST_SYNC=1` works too):

```bash
neo-node --config neo_testnet_node.toml --fast-sync
```

Use the NGD package on MainNet:

```bash
neo-node --network mainnet --storage ./data/mainnet --fast-sync-url https://sync.ngd.network/config.json
```

Or permanently in the profile:

```toml
[fast_sync]
enabled = true
auto = true
# Leave source_url unset for the defaults above.
# source_url = "https://sync.ngd.network/config.json"
# cache_dir = "./data/bootstrap"
# keep_package = false
```

Requirements (fail fast, before networking starts):

- the `mdbx` storage backend with a storage path (`--storage` or
  `[storage.path]`); fast sync cannot run in the in-memory backend;
- a MainNet or TestNet network magic (or a configured NCSP catalog mirror).

An explicit `--import-acc PATH` takes precedence: the operator already
supplied a package, so no automatic selection runs.

## What happens on boot

1. **Catalog fetch** — the node reads the selected catalog and maps its
   network to the `n3mainnet` / `n3testnet` entry. The legacy N2 `mainnet`
   entry is ignored. The signed `NCSP v3` catalog also requires a matching
   `config.json.sig`.
2. **Local height check** — if the local chain is already at or above the
   catalog tip, the bootstrap is a no-op and the node starts normally. An
   `NCSP v3` package refuses to wipe a store whose height is already greater
   than `0`. A lagging node must catch up over P2P, or the operator must
   start from an empty `--storage` directory.
3. **Package selection** — the smallest package the local chain can resume
   from: a tail increment whose `start <= local height < end` (largest `start`
   wins), or the full archive otherwise. The importer skips records at or
   below the local height, so resuming mid-chain is exact.
4. **Download** — resumable HTTP with range requests, up to 10 attempts with
   backoff, progress logs every 30 s, and SHA-256 or MD5 verification against
   the catalog. A complete-but-corrupt file is deleted and re-downloaded; a
   partial file is resumed. An already-verified file in `cache_dir` is reused
   without network access.
5. **Extraction & import** — an `.acc` payload is extracted (archive entry
   names are flattened to their file name, so an archive cannot write outside
   `cache_dir`) and imported through the regular accelerated importer. An
   `.ncsp` package is verified and imported from the file header version.
6. **Cleanup** — the archive, extracted payload, and offset index are removed
   unless `keep_package = true`. The node then joins the network and syncs the
   remaining tail blocks over P2P normally.

## Acceleration measures (automatic)

When fast sync is active the node applies the import-tuned defaults before
the storage backend is constructed. Explicit operator settings are never
overridden:

| Setting | Fast-sync default | Override |
|---------|-------------------|----------|
| `NEO_IMPORT_EMPTY_BATCH_SIZE` | `2048` for `.acc` | 0 or 1 disables batching. Larger values are capped at 4096. |
| `NEO_IMPORT_FLUSH_INTERVAL` | `1000000` blocks between periodic durable MDBX checkpoints | Set a positive integer. A completed import also flushes at its final boundary. |
| `NEO_IMPORT_STOP_HEIGHT` | Unset | Inclusive `.acc` height in the range 0–4294967295. An invalid value fails the import. |

Use `--import-only` for a bounded `.acc` replay. Later P2P synchronization
does not use the import limit. Neither NCSP nor NeoFS is an `.acc` stream.

When importing signed `.ncsp` packages, `neo-node` verifies the detached
`ML-DSA-65` `.ncsp.sig` envelope before touching disk. An `NCSP v3` package
combines a verified cutoff state snapshot (live contract state, columnar window
headers, unsigned window transactions, and historical transaction hashes) with
optional untrusted non-native token holder hints (re-verified locally via NeoVM)
and optional full replayable tail blocks for authentic `ApplicationLogs`,
`TokensTracker`, and `StateRoot` progression; see [ncsp-v3.md](ncsp-v3.md).
Legacy `v1` and `v2` `.ncsp` containers are rejected fail-closed.

The importer's fast-sync execution mode (no mempool, no relay, batched state
commits) is engaged automatically for package imports — the same path used by
`--import-acc`.

## Files

| Path | Purpose |
|------|---------|
| `cache_dir` (default `./data/bootstrap`) | package download + extraction |
| `cache_dir/<md5>.zip` | the verified package archive (reused across restarts) |
| `cache_dir/<name>.acc` | extracted payload (removed after import unless `keep_package`) |

## Limitations

- Package availability is up to the selected catalog; if no package covers the
  local height, boot fails with a clear error rather than silently syncing
  from scratch.
- Fast sync imports one package per boot. The tail between the package end
  and the network tip is synced over P2P like a normal catch-up.
- NGD publishes MD5 as its integrity check; it protects against corruption
  and mirrors, not against a compromised origin. The signed `NCSP v3` path
  adds the catalog and package `ML-DSA-65` signatures plus the external
  state-root check.

## API reference

| Surface | Role |
| --- | --- |
| `[fast_sync] auto` | Fresh-storage automatic bootstrap. Default `true`. |
| `[fast_sync] source_url` | Catalog used when `url` is unset. Unset selects the MainNet `NCSP v3` catalog or the TestNet NGD catalog. |
| `[fast_sync] url` / `--fast-sync-url` | Explicit package or catalog URL. An NGD URL selects the NGD package. |
| `[fast_sync] trusted_state_root` / `--trusted-state-root` | Optional `HEIGHT:ROOT` pin for `NCSP v3`. |
| `NEO_NCSP_ML_DSA_PUBKEY` | Optional verifying-key override. The published MainNet catalog uses the built-in key when this is unset. |
| `NEO_NCSP_STATE_ROOT_RPC` | Optional comma-separated RPC override for the external tip check. |

## Usage examples

Default MainNet fresh node:

```bash
neo-node --network mainnet --storage ./data/mainnet
```

MainNet node that must use the NGD package:

```bash
neo-node --network mainnet --storage ./data/mainnet --fast-sync-url https://sync.ngd.network/config.json
```

```toml
[fast_sync]
source_url = "https://sync.ngd.network/config.json"
```

## Tests

`resolve_download_target_defaults_to_ncsp_on_mainnet_and_honors_explicit_ngd`
checks that an unset MainNet catalog selects the signed `NCSP v3` URL, that
an unset TestNet catalog selects NGD, and that an explicit NGD `source_url`
or `--fast-sync-url` keeps the NGD catalog. `url_selects_ngd_package_for_acc_and_ngd_hosts`
checks `.acc` URLs and `sync.ngd.network` hosts.
