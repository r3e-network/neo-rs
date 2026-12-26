# NCSP module layout

The NCSP v3 implementation is split by responsibility. Each module stays small enough to review on its own. Public crate paths used by the rest of `neo-node` stay on `sync::ncsp`.

## Overview

`neo-node/src/sync/ncsp/` owns the `NCSP v3` package format, export, import, post-quantum signatures, and the operator signing commands. Legacy `v1` and `v2` container formats have been removed; `--export-ncsp` and `--import-ncsp` operate exclusively on `NCSP v3` (both single-store state snapshots with `cutoff_height == tip_height` and two-store stateful tail packages with `cutoff_height < tip_height`).

## Module map

| Path | Responsibility |
| --- | --- |
| `ncsp/mod.rs` | Crate-facing re-exports |
| `ncsp/format/` | `NCSP v3` wire constants, header, `NcspV3Manifest` / `CutoffManifest`, package I/O, compression codecs |
| `ncsp/state_snapshot/` | Cutoff state snapshot helpers: prefix-compressed KV frames, compact ledger records, anchor window assembly, MPT preflight & store bootstrap, pinned `--trusted-state-root` |
| `ncsp/v3/` | `NCSP v3` export, Section 6 NeoVM token-holder hint verification, Section 7 tail replay, and 4-phase zero-trust import |
| `ncsp/verify.rs` | Tip header BFT witness and committee `StateRoot` witness verification |
| `ncsp/window_codec.rs` | Columnar window headers, unsigned transactions, historical hashes, conflict stubs |
| `ncsp/detached_signature.rs` | `NMS1` `ML-DSA-65` envelope sign and verify |
| `ncsp/signing_key.rs` | Encrypted operator key files |
| `ncsp/signing_command.rs` | `neo-node ncsp` command execution |
| `ncsp/external_roots.rs` | Fetch and parse external `getstateroot` / `getblockhash` tip anchors |
| `ncsp/published_trust.rs` | Built-in MainNet catalog verifying key and default state-root RPC list |
| `fast_sync/catalog_source.rs` | Default catalog selection and explicit NGD override |
| `cli/` | Command enums, `NodeCli` flags, subcommand normalization, CLI tests |
| `startup/run/` | Early CLI checks, bootstrap, maintenance, offline inspection |

## Usage

```bash
neo-node ncsp keygen --out ./keys/ncsp-signer.json --password-file ./keys/ncsp-signer.pass
# Single-store NCSP v3 state snapshot (cutoff == tip)
neo-node --storage ./data/mainnet --export-ncsp ./chain.ncsp
# Two-store NCSP v3 stateful export (cutoff state + Section 6 hints + full tail blocks)
neo-node --storage ./data/mainnet-tip --export-ncsp ./chain-v3.ncsp --export-ncsp-cutoff-storage ./data/mainnet-cutoff
neo-node ncsp sign --key ./keys/ncsp-signer.json --password-file ./keys/ncsp-signer.pass --package ./chain.ncsp
```

## Tests

`cargo test -p neo-node --bin neo-node ncsp` runs the full `NCSP v3` single-store and two-store round-trip, Section 6 NeoVM verification, mutation fuzzing, legacy header rejection, detached signature, and CLI normalization test suite.
