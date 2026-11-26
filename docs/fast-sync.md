# NGD Data-Package Fast Sync

`neo-node` can bootstrap a fresh (or behind) MainNet/TestNet chain directly
from the NGD data packages instead of syncing block-by-block over P2P from
height 0. One switch enables everything: package selection, download,
verification, import, and the import acceleration measures.

## Enabling it

Per run (env var `NEO_FAST_SYNC=1` works too):

```bash
neo-node --config neo_testnet_node.toml --fast-sync
```

Or permanently in the profile:

```toml
[fast_sync]
enabled = true
# source_url = "https://sync.ngd.network/config.json"  # default; mirrors only
# cache_dir = "./data/bootstrap"
# keep_package = false
```

Requirements (fail fast, before networking starts):

- the `rocksdb` storage backend with a storage path (`--storage` or
  `[storage.path]`); fast sync cannot run in the in-memory backend;
- a MainNet or TestNet network magic (private networks have no NGD packages);
- the `full` cargo feature (the importer's RocksDB checkpoint verification
  lives there).

An explicit `--import-acc PATH` takes precedence: the operator already
supplied a package, so no automatic selection runs.

## What happens on boot

1. **Catalog fetch** — the node reads the NGD sync catalog
   (`https://sync.ngd.network/config.json`) and maps its network to the
   `n3mainnet` / `n3testnet` entry. The legacy N2 `mainnet` entry is ignored.
2. **Local height check** — if the local chain is already at or above the
   catalog tip, the bootstrap is a no-op and the node starts normally. This
   makes `[fast_sync] enabled = true` safe to leave on across restarts.
3. **Package selection** — the smallest package the local chain can resume
   from: a tail increment whose `start <= local height < end` (largest `start`
   wins), or the full archive otherwise. The importer skips records at or
   below the local height, so resuming mid-chain is exact.
4. **Download** — resumable HTTP with range requests, up to 10 attempts with
   backoff, progress logs every 30 s, and MD5 verification against the
   catalog. A complete-but-corrupt file is deleted and re-downloaded; a
   partial file is resumed. An already-verified file in `cache_dir` is reused
   without network access.
5. **Extraction & import** — the `.acc` payload is extracted (archive entry
   names are flattened to their file name, so an archive cannot write outside
   `cache_dir`) and imported through the regular accelerated importer.
6. **Cleanup** — the archive, extracted payload, and offset index are removed
   unless `keep_package = true`. The node then joins the network and syncs the
   remaining tail blocks over P2P normally.

## Acceleration measures (automatic)

When fast sync is active the node applies the import-tuned defaults before
the storage backend is constructed. Explicit operator settings are never
overridden:

| Setting | Fast-sync default | Override |
|---------|-------------------|----------|
| `NEO_ROCKSDB_BATCH_PROFILE` | `high_throughput` | set the env var |
| `NEO_IMPORT_EMPTY_BATCH_SIZE` | `512` (empty-block write-back batching) | set the env var |
| `[storage] write_buffer_size` | `16` (MiB RocksDB memtable) | set the value in `[storage]` |

The memtable default applies to every package import, `--fast-sync` and
`--import-acc` alike, and only while `[storage] write_buffer_size` is unset. A
small memtable inserts random state keys faster and shortens the flush each
checkpoint waits for. The node keeps that memtable size until it restarts.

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

- Package availability is up to the NGD catalog; if no package covers the
  local height, boot fails with a clear error rather than silently syncing
  from scratch.
- Fast sync imports one package per boot. The tail between the package end
  and the network tip is synced over P2P like a normal catch-up.
- MD5 is the integrity check NGD publishes; it protects against corruption
  and mirrors, not against a compromised origin.
