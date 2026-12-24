# NCSP v2 state-first package

`NCSP v2` (`version = 2`) bootstraps a node from the live contract state at height `H` plus the ledger facts that later execution and contract reads consume. It does not replay historical blocks in the VM.

`NCSP v1` remains the default `--export-ncsp` format. `--export-ncsp --export-ncsp-state` writes v2. `--import-ncsp` and `--fast-sync` read the file header and dispatch on `version`. Source layout is listed in [ncsp-modules.md](ncsp-modules.md).

Packages exported before this layout must be exported again. The version byte stays `2`.

## What the package contains

| Section | Contents |
| --- | --- |
| Header | `NCSP` magic, version `2`, manifest lengths, SHA-256 prefix of the compressed manifest |
| Section 1 | Network magic, genesis hash, tip height `H`, tip header, state-root anchor at `H`, anchor-window start `F`, parent hash of `F - 1`, state-entry count, ledger-record count |
| Section 4 | Active contract key/value pairs at `H`, excluding `LedgerContract` (`-4`) and StateService (`i32::MIN`). Keys are strictly ascending. Each frame stores prefix-delta keys, Zstd payload, and a SHA-256 prefix |
| Section 5 | A genesis header-column frame, window header-column frames for `F..=H`, unsigned window transactions with height and VM state, historical transaction hashes below `F`, and conflict stubs that are still traceable |

MPT branch and extension nodes are rebuilt locally from the Section 4 leaves. They are not transported.

Witnesses are omitted except the tip header witness and the state-root witness in the manifest. `Ledger.getBlock` does not return a header witness. `Ledger.getTransaction` does not return witness scripts. The transaction hash is computed from the unsigned body.

## Window headers

Index, previous hash, block hash, and the Merkle root of an empty block are recomputed. Version and `next_consensus` are run-length encoded. Timestamps and primary indices are stored as deltas. Nonces are stored raw. A Merkle root is stored only when the block has transactions, together with that block's transaction hashes.

Genesis is written in its own column frame because height `0` is not adjacent to `F` when `F > 1`. Each later frame stores a consecutive index run, so the decoder can assign `start + i`.

On the MainNet window at height `15929943`, version never changed, `next_consensus` changed once, and the primary-index column compressed to 738 bytes. The remaining header bytes are mostly nonces and non-empty Merkle roots.

## Why the ledger window is `MaxTraceableBlocks`

Transaction expiry (`valid_until_block`) uses `MaxValidUntilBlockIncrement` (default 5,760). That bound stops replay of the same expired transaction. It does not cover the other ledger checks:

- `LedgerContract.ContainsTransaction` is true for any stored full transaction or hash-only record, with no traceable-height limit. C# `Conflicts.Verify` accepts the attribute only when that call returns false.
- Duplicate detection treats any stored full transaction record as `AlreadyExists`.
- Conflict stubs are enforced only while `block_index + MaxTraceableBlocks > current_index`.
- Contract calls `getBlock`, `getTransaction`, `getTransactionHeight`, `getTransactionSigners`, `getTransactionVMState`, and `getTransactionFromBlock` return data only inside `MaxTraceableBlocks`.

`F` is therefore `H + 1 - MaxTraceableBlocks`, using the value read from the export snapshot (Policy storage when that setting is active, otherwise the protocol default). A caller-supplied `--export-ncsp-traceable-window` may be larger than `MaxTraceableBlocks`. A smaller window is rejected.

A transaction below `F` is stored as a hash-only record: kind `0x03` plus the block height. `ContainsTransaction` returns true. Traceable getters return null because the height is outside the window. The record does not invent a transaction body.

RPC `getblock` for heights `1..F-1` is unavailable after import. RPC methods that return raw witnesses do not recover the omitted signature bytes. Contract reads inside the traceable window still see the same contract-visible fields as a full node.

## Trust

The `.ncsp` wire format is unchanged. Ledger bytes stay inside the existing package. A detached `ML-DSA-65` signature binds those bytes without adding fields to the package.

A non-test import refuses to modify storage unless the package signature verifies. The verifying key is `NEO_NCSP_ML_DSA_PUBKEY` when that variable is set, otherwise the published MainNet `ML-DSA-65` key. The signature covers historical hashes, conflict stubs, window VM states, and every other payload byte.

When `--trusted-state-root`, `NEO_TRUSTED_STATE_ROOT`, or `[fast_sync] trusted_state_root` is set, the value must be `HEIGHT:ROOT_HASH` and must match the manifest tip and root. A bare root is rejected, because non-ledger state can repeat across empty blocks. When the operator does not pin a root, production import uses the matching external RPC `getstateroot(H)` and `getblockhash(H)` as the independent height and root.

The manifest may carry the tip state-root committee witness. When that witness is present, production import verifies it against `Role.StateValidator` from the imported state, using the same `StateRoot.Verify` rules as a full node. An invalid package witness is rejected. This check adds no package fields.

Production import also fetches `getstateroot(H)` and `getblockhash(H)` from independent RPC endpoints. The endpoint list is `NEO_NCSP_STATE_ROOT_RPC` or `NEO_REFERENCE_ROOTS_RPC` when set, otherwise the built-in MainNet seeds `http://seed1.neo.org:10332` and `https://mainnet1.neo.coz.io:443`. Every responding endpoint must return the same root and tip hash as the package. At least one response must carry a state-validator witness. After the local state is written, that external witness is verified against the imported `Role.StateValidator` set. Production import requires at least one verified committee witness, from the package or from the external RPC. A disagreeing root, an unsigned root, or an invalid witness is rejected.

These `NCSP v2` checks run for the signed catalog and for `--import-ncsp`. They do not run when the operator selected an NGD `.acc` package.

After the signature, pinned root, package witness, and external signed root hold, the imported NeoToken state fixes the tip header witness, and the reconstructed window hash chain plus transaction Merkle roots fix `F..=H`.

Import then rebuilds the MPT from the written leaves and requires the computed root to equal the manifest root byte for byte. After Section 4 is written, the importer recomputes `MaxTraceableBlocks` from the imported Policy storage and rejects an `F` that leaves a shorter window than that limit.

The current `zkvm` guest proves MPT transitions and a pure-computation script subset. It does not prove native contracts or block witnesses, so it is not an import trust anchor.

## Import sequence

1. Refuse the import when the local chain height is already greater than `0`. `NCSP v2` replaces the store; it does not resume a lagging chain.
2. Verify the ML-DSA package signature, the `HEIGHT:ROOT` pin, the package framing, and the external signed state root plus tip hash from the configured RPC endpoints.
3. Reconstruct genesis and window headers from the columns. Verify the genesis hash, the window hash chain, Merkle roots, the tip header hash, and that no bytes follow `TAG_EOF`.
4. Preflight the package in memory: excluded contract ids, historical-hash window, `MaxTraceableBlocks`, rebuilt MPT root, and committee witnesses. A preflight failure leaves the live store unchanged.
5. Stop the async state-root pipeline if it is running.
6. Delete every existing key, including a genesis state written earlier in startup.
7. Write Section 4 in batches, rebuild the MPT, compare the root, reject a window shorter than imported `MaxTraceableBlocks`, and verify the package and external state-root committee witnesses against imported state validators.
8. Write hash-only historical records, window transactions, conflict stubs, genesis, the `F - 1` hash, window blocks, `PREFIX_CURRENT_BLOCK`, and `PREFIX_TRACEABLE_LEDGER_FLOOR = F`.
9. Verify the tip header witness against validators derived from the imported state.
10. Recover the state-service baseline, clear execution caches, drop the process-wide GAS-per-block memo, and reanchor `LedgerContext` and `HeaderCache` to height `H`.

A failed import after step 6 can leave a partial store. Retry from an empty storage directory.

## Export

The exporter reads the store without executing blocks. If a local state-root record exists at `H`, that root and witness are copied into the manifest. Otherwise the exporter rebuilds the root from the plain state in a temporary store. The rebuilt root must match the stored root when both exist.

Window transactions are written as unsigned bodies. Transactions below `F` contribute only their hash and height.

The MainNet package exported at height `15929943` is `320348807` bytes (`305.51 MiB`). The previous v2 layout for the same height was `2036783862` bytes.

## Validation

`NeoToken` `PostPersist` reads `gasPerBlock` at `PersistingBlock.Index + 1`, matching C# `GetGasPerBlock` after `Ledger.PostPersist` has written the tip. The lookup uses the persisting block index rather than `Ledger.currentIndex()`, because a missing current-block pointer reads as height `0` and would select the genesis `5 GAS` record. A missing committee cache fails the persist instead of skipping the mint. The node test `ncsp_v2_roundtrip_keeps_traceable_ledger_and_rejects_tampering` clears operator trust environment variables, then checks a successful import against the source store: plain contract state, `ContainsTransaction` for every historical transaction, traceable block hashes, and the state root. When the source state root carries a committee witness, import verifies that witness; a mutated witness must fail closed. `ncsp_v2_refuses_to_wipe_non_empty_lagging_chain` and `ncsp_v2_rejects_bad_tip_witness_without_wiping_store` check that a non-empty store and a failed preflight leave existing keys in place. `external_state_root_parser_requires_matching_height_and_optional_witness` checks RPC payload decoding. A transaction below `F` remains visible to `ContainsTransaction` and is not returned by `getTransaction`. The test `ncsp_v2_state_matches_source_and_mutated_packages_fail_closed` feeds truncated files, random bytes, and single-byte mutations of a valid package into the importer. Each case must return an error or reproduce the source state. A panic fails the test.

`formal/coqlib/ncsp_v2_header.v` states the header reconstruction invariants: implicit indices increase by one, an empty block contributes the zero Merkle root, and a chain whose every previous hash equals the parent hash stays linked.

## Operator commands

```bash
neo-node --storage ./data/mainnet --export-ncsp ./chain.ncsp --export-ncsp-state
neo-node --storage ./data/fresh --import-ncsp ./chain.ncsp --trusted-state-root <height>:<64-hex-root> --import-only
```

Place `<package>.ncsp.sig` beside the package. The signature file is not part of the `.ncsp` payload. Create the key and signature with `neo-node ncsp`; see [ncsp-signing.md](ncsp-signing.md). Set `NEO_NCSP_ML_DSA_PUBKEY` only to override the published verifying key.

Set `NEO_NCSP_STATE_ROOT_RPC` to override the built-in MainNet RPC list. Production import uses those endpoints to fetch the signed tip state root and tip block hash.

```toml
[fast_sync]
trusted_state_root = "<height>:<64-hex-root>"
```
