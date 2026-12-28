# NCSP module layout

`neo-node/src/sync/ncsp/` owns local NCSP verification, import, export and
operator signatures. Callers use `sync::ncsp`. The compact exporter remains
the default. Index restoration requires a separate, explicit decision.

## Entry points and compatibility

| Input | Entry point | Acceptance rule |
| --- | --- | --- |
| Local compact v3 | `--import-ncsp PATH` → `import_local` → `import_ncsp_file` | Verify a signed v3 package with independent RPC evidence. The `import_ncsp_file` re-export remains the v3 reader. |
| Downloaded compact package | `run_ngd_fast_sync` → `import_downloaded_ncsp` | Normally v3. Only the default signed MainNet catalog can select `ImportLayout::Mainnet15929943` for the [pinned v2 cutoff](fast-sync.md#single-mainnet-v2-exception). |
| Indexed v4 | `--trust-ncsp-indexes` or `[fast_sync] trust_indexes = true` → `indexed::import` | Require the explicitly supplied operator key, signature, RPC commitments and compatible enabled stores. A v4 file cannot enable this option itself. |
| Offline v4 inspection | `neo-node ncsp inspect` → `indexed::inspect` | Check signature and record structure. `--expect-id` checks logical content. The optional `--state-input` and `--state-stream` outputs are mutually exclusive. |
| Export | `--export-ncsp PATH` → `export_ncsp_v3` or, with `--export-ncsp-indexes`, `indexed::export` | v3 accepts a cutoff and optional replay tail. v4 exports the current source tip and its configured logical stores. Both write the finished package before a separate signing step. |

A local `--import-acc` input identified as NCSP by extension or magic also
uses the local NCSP dispatch. Header probes and `ncsp verify` each check
only part of the import requirements. A signature check alone cannot admit
a legacy container, authorize indexes or establish chain identity.
The optional [v4 package pin](fast-sync.md#pin-the-approved-v4-file)
checks the signed file digest on import and the recorded source on restart.

## Module map

Paths below are relative to `neo-node/src/` unless otherwise specified.

| Path | Responsibility |
| --- | --- |
| `sync/ncsp/mod.rs` | Crate-facing re-exports, local dispatch and staged package publication |
| `sync/ncsp/format/` | Compact header, `NcspV3Manifest`, `CutoffManifest`, compression and the restricted single-height v2 reader |
| `sync/ncsp/state_snapshot/` | Plain contract state, traceable ledger assembly, window and MPT checks, ordered batched ledger writes, import marker and rollback |
| `sync/ncsp/window_codec.rs` | Columnar headers, unsigned transactions, historical hashes and conflict stubs |
| `sync/ncsp/oracle.rs` | Additional history needed for pending Oracle requests |
| `sync/ncsp/v3/` | Compact export, frame decoding, Section 6 NeoVM holder checks, Section 7 replay and tip verification |
| `sync/ncsp/indexed/` | v4 inspection, logical record filtering, ledger and receipt checks, index refresh and archive compatibility. Export and import apply the configured Huyao activation height to TemporaryStorage. Offline inspection checks the record layout only. |
| `sync/ncsp/history.rs` | Index flush and compact import provenance. `neo-system/src/snapshot_history.rs` defines the shared record. |
| `sync/ncsp/verify.rs` | Header consensus witnesses and designated state-validator witnesses at the corresponding heights |
| `sync/ncsp/external_roots.rs` | Independent `getstateroot` and `getblockhash` checks at the tip and, when needed, a distinct cutoff |
| `sync/ncsp/published_trust.rs` | Published MainNet verifying key and default reference RPC list |
| `sync/ncsp/detached_signature.rs` | `NMS1` detached package and catalog signatures |
| `sync/ncsp/signing_key.rs`, `sync/ncsp/signing_command.rs` | Operator key files and `neo-node ncsp` commands |
| `sync/fast_sync.rs`, `sync/fast_sync/catalog_source.rs` | Catalog policy, source selection, download and version dispatch |
| `cli/`, `startup/cli.rs`, `startup/run/` | Flags, role and service preflight, offline export and startup import |

## Usage

For a stopped MainNet source with the indicated storage path, the first
command writes a compact snapshot. The second adds a replay tail by taking
the cutoff from a separate, earlier store on that chain.

```bash
neo-node --network mainnet --storage ./data/mainnet --export-ncsp ./chain.ncsp
neo-node --network mainnet --storage ./data/mainnet-tip \
  --export-ncsp ./chain-v3.ncsp --export-ncsp-cutoff-storage ./data/mainnet-cutoff
```

See [compact export and token hints](ncsp-v3.md#operator-commands),
[operator signing](ncsp-signing.md) and
[role index migration](fast-sync.md#restore-role-indexes-with-ncsp-v4)
for end-to-end commands. The snapshot records the history present at
import. It does not grant signing authority or supply missing earlier data.

## Tests

From a source checkout, `cargo test -p neo-node --bin neo-node ncsp`
selects tests matching `ncsp`, including compact round trips and holder
verification. `sync/ncsp/tests/indexed.rs` covers full and pruned receivers,
continued indexing after restore, incompatible settings and missing
historical roots. Check `sync/fast_sync/tests.rs` separately for catalog
policy. Offline fixtures can use synthetic roots without live reference
RPCs. Production imports always check independent evidence.
