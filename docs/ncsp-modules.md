# NCSP module layout

The NCSP implementation is split by responsibility. Each module stays small enough to review on its own. Public crate paths used by the rest of `neo-node` stay on `sync::ncsp`.

## Overview

`neo-node/src/sync/ncsp/` owns package format, export, import, post-quantum signatures, and the operator signing commands. `cli.rs` no longer holds every subcommand in one file. Startup signing dispatch no longer lives at the bottom of `startup/run.rs`.

## Module map

| Path | Responsibility |
| --- | --- |
| `ncsp/mod.rs` | Crate-facing re-exports |
| `ncsp/format/` | Wire constants, headers, `v1`/`v2`/`v3` manifests (`manifest_v3.rs`), ancient records, traceable frames, codecs |
| `ncsp/export.rs` | `NCSP v1` replay export |
| `ncsp/import/` | Package dispatch (`v1`/`v2`/`v3`), frame readers, tip header and state-root witness checks, and `NCSP v1` replay |
| `ncsp/v2/` | `NCSP v2` state-first export and import |
| `ncsp/v3/` | `NCSP v3` verifiable stateful export, Section 6 NeoVM hint verification, Section 7 tail replay, and 4-phase import |
| `ncsp/window_codec.rs` | Columnar window headers, unsigned transactions, historical hashes, conflict stubs |
| `ncsp/detached_signature.rs` | `NMS1` `ML-DSA-65` envelope sign and verify |
| `ncsp/signing_key.rs` | Encrypted operator key files |
| `ncsp/signing_command.rs` | `neo-node ncsp` command execution |
| `ncsp/external_roots.rs` | Fetch and parse external `getstateroot` / `getblockhash` tip anchors |
| `ncsp/published_trust.rs` | Built-in MainNet catalog verifying key and default state-root RPC list |
| `fast_sync/catalog_source.rs` | Default catalog selection and explicit NGD override |
| `ncsp/zk_verifier.rs` | Optional empty-chain proof envelope |
| `cli/` | Command enums, `NodeCli` flags, subcommand normalization, CLI tests |
| `startup/run/` | Early CLI checks, bootstrap, maintenance, offline inspection |

## Design

Format codecs stay independent of storage. Export reads a live store. Import verifies trust anchors and writes a destination store. Signature verification hashes the finished package bytes and does not change the `.ncsp` layout.

`cli/mod.rs` re-exports `NodeCli` and `NcspCommand` so existing `crate::cli::NodeCli` imports keep working.

## Usage

Operators still run:

```bash
neo-node ncsp keygen --out ./keys/ncsp-signer.json --password-file ./keys/ncsp-signer.pass
# NCSP v2 state-first export
neo-node --storage ./data/mainnet --export-ncsp ./chain.ncsp --export-ncsp-state
# NCSP v3 verifiable stateful export (cutoff state + Section 6 hints + full tail blocks)
neo-node --storage ./data/mainnet-tip --export-ncsp ./chain-v3.ncsp --export-ncsp-cutoff-storage ./data/mainnet-cutoff
neo-node ncsp sign --key ./keys/ncsp-signer.json --password-file ./keys/ncsp-signer.pass --package ./chain.ncsp
```

## Tests

Existing NCSP round-trip, tamper, signature, and CLI normalization tests continue to cover the split modules. The `NCSP v2` tests clear `NEO_TRUSTED_STATE_ROOT` and the related NCSP trust variables so a live MainNet pin cannot leak into mock-height imports. A successful build plus `cargo test -p neo-node --bin neo-node ncsp` is the regression check after the move. Catalog selection tests check that MainNet defaults to the signed `NCSP v2` catalog and that an explicit NGD URL keeps the NGD package.
