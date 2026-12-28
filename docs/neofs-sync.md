# NeoFS Archive Block Sync

`neo-node` can bootstrap a fresh (or behind) chain from a NeoFS container of
block objects instead of syncing block-by-block over P2P from height 0. This
is the Rust port of neo-go's block fetcher (`pkg/services/blockfetcher`). Like
the NGD package fast sync it runs before networking starts, but it streams
serialized blocks from any NeoFS storage node and applies them through the
regular, fully validating persistence path.

## Container layout

- One object per block; the payload is the raw serialized block (the same
  bytes the P2P protocol carries).
- Every object carries a numeric height attribute (default attribute name
  `Block`).
- The container itself carries a `Magic` attribute with the decimal network
  magic; the node fails fast unless it matches the configured network.

Archive containers are public, so the mandatory NeoFS request signatures are
produced with a fresh ephemeral key per boot: the signer identity is
unconstrained for public containers and nothing secret is persisted.

## Enabling it

This is an N3 block reader. To operate a storage node, follow the
[NeoFS storage role](NODE_ROLES.md#neofs-storage) instead.
Use a binary built with `neofs-sync` or `full`. Save the following
section in a new `archive-reader.toml`, replacing the example address
and container with a source for your chosen network.

```toml
[neofs_sync]
enabled = false
addresses = ["grpc://node1.frostfs.info:8080"]
container_id = "C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc"
# block_attribute = "Block"   # numeric height attribute name
# workers = 8                 # concurrent object downloads
# search_page_size = 1000     # objects per search page (max 1000)
# stop_at = 0                 # stop height; 0 = archive tip
```

For a single MainNet run, enable the reader on the command line. To keep
it enabled on later boots, set `enabled = true` and omit `--neofs-sync`.

```bash
neo-node --network mainnet --config archive-reader.toml --storage ./data/archive-reader --neofs-sync
```

The reader requires the following.

- the `mdbx` storage backend with a storage path (`--storage` or
  `[storage.path]`); archive sync cannot run in the in-memory backend;
- at least one storage node `address` and a base58 `container_id` (validated
  with SDK-compatible error wording before any network call);
- the `neofs-sync` cargo feature (part of `full`). Without the feature, an
  enabled profile section aborts boot with instructions instead of silently
  skipping the bootstrap.

An explicit `--import-acc PATH` or `--import-ncsp PATH` takes precedence.
The node skips archive sync for that run.

## What happens on boot

1. **Magic gate** — the node reads the container and fails unless its `Magic`
   attribute equals the configured network magic.
2. **Local height check** — the loop searches for objects with
   `attribute >= local_height + 1`; if the archive has none above the local
   tip, the bootstrap is a no-op and the node starts normally. This makes
   `[neofs_sync] enabled = true` safe to leave on across restarts.
3. **Paged search** — one search page at a time (numeric GE filter, up to
   `search_page_size` objects per page), so the object list is never fully
   materialized regardless of container size.
4. **Bounded download** — up to `workers` objects in flight; every archive
   request dials the pool's current node and rotates to the next node on
   failure (three dial-request rounds per call, plus per-RPC retries inside
   the client). Each GET is SHA-256 payload-verified by the client.
5. **Ordered apply** — blocks are applied strictly in height order through
   the regular persistence path (`persist_block_without_runtime_cache`),
   which performs the full ledger validation of every block, including
   sequence-gap and prev-hash frontier checks. Like neo-go, the fetcher stops
   on the first error instead of skipping it.
6. **Completion** — the loop repeats until the archive has no object above
   the local tip (or `stop_at`), then the node joins the network and syncs
   the remaining tail blocks over P2P normally.

Progress is logged every 500 applied blocks (height and rate).

## Combining with package fast sync

Requesting NeoFS sync suppresses automatic package downloads. If you
also request [package fast sync](fast-sync.md) explicitly, the package
import runs first and the reader continues above the imported tip.

## Limitations

- The archive is third-party content. Every block is fully validated before
  it is persisted and any invalid block aborts the bootstrap, but the
  operator still chooses which container to trust: the `Magic` attribute
  identifies the network, not the publisher.
- Only blocks are fetched. The neo-go state fetcher (contract-storage state
  objects) is not ported: it requires ledger storage-sync APIs this node does
  not expose yet.
- Blocks are applied one at a time with full execution, so this path is
  slower per block than the `.acc` state importer; its advantage is a ledger
  built by this node instead of a trusted state snapshot.
- Headers-only mode (range reads of block headers, neo-go `Headers` mode) is
  not implemented.
