# NCSP v3 verifiable stateful fast sync

`--export-ncsp PATH` writes v3 by default. A single-store export uses the
current tip as its cutoff. A two-store export adds full blocks between the
cutoff and a later tip so the recipient can rebuild recent execution history.
Use [indexed v4](fast-sync.md#restore-role-indexes-with-ncsp-v4) to carry
existing, operator-attested indexes instead. The
[single MainNet v2 exception](fast-sync.md#single-mainnet-v2-exception)
applies only to the default signed catalog. A normal local v3 import rejects
v1 and v2 headers. See [module layout](ncsp-modules.md) for dispatch paths.

## Package layout

| Section | Contents |
| --- | --- |
| Header | `NCSP` magic, version `3`, manifest lengths, SHA-256 prefix of the compressed manifest |
| Section 1 (`NcspV3Manifest`) | Network magic, genesis hash, cutoff and tip heights, headers and state roots with optional root witnesses, `anchor_window_start`, `window_prev_hash` and record counts |
| Section 4 | Active plain contract key/value pairs at `cutoff_height` (excluding `LedgerContract` `-4` and `StateService` `i32::MIN`), strictly ascending, prefix-delta + Zstd frames |
| Section 5 | Columnar genesis and traceable-window headers (`anchor_window_start..=cutoff_height`), unsigned window transactions and ledger VM states, historical transaction hashes below the window and conflict stubs |
| Section 6 | Optional non-native NEP-17/NEP-11 holder hints with standard, asset, account and, for NEP-11, token ID. No amounts. |
| Section 7 | Full replayable blocks for `cutoff_height + 1 ..= tip_height` in Zstd-compressed frames |

## Import checks

1. **Check the signed package and independent evidence.** Verify the
   detached `ML-DSA-65` signature, network, genesis and optional tip pin.
   Production imports request `getstateroot` and `getblockhash` at the tip
   from independent RPCs. Every endpoint must agree and at least one must
   supply a state-validator witness. When the cutoff equals the tip, reuse
   that evidence. For a distinct cutoff, verify its stored witness if present.
   If missing, fetch the same evidence at the cutoff. A tip signature at a
   different height cannot fill this gap.
2. **Rebuild the cutoff.** Check the ledger window and the cutoff header's
   dBFT witness. Separately check the state-root witness against the
   designated state validators at that height. Rebuild the MPT from the
   plain state and require the computed root to match. TokensTracker can seed
   native NEO and GAS balances from this state.
3. **Check holders and replay the tail.** For enabled token standards,
   run the Section 6 calls below. Verify the full tail's continuity, parent
   hashes and Merkle roots. Execute Section 7 through `NeoSystem` to produce
   local receipts, balances, transfers and state roots, subject to the
   configured services and retention.
4. **Check the tip and finish the import.** With a replay tail, compare the
   locally computed root with the manifest, validate the state-root and
   header witnesses at the tip and persist the validated root. With no tail,
   the cutoff already supplies the tip. An enabled ApplicationLogs service
   records an unexecuted anchor at that height. This anchor supplies no receipt.
   The node checks enabled indexes and flushes before marking the import
   complete.

### Contract checks at the cutoff

For NEP-17 the node calls `balanceOf(account)` in NeoVM. Only positive
integer balances are seeded. An optional `totalSupply()` comparison helps
spot discrepancies but cannot enumerate missing holders. For NEP-11 it
checks `ownerOf(tokenId)` for indivisible tokens or
`balanceOf(account, tokenId)` for divisible tokens. Failed calls and
unverified balances do not produce positive balance entries.

Missing hints can leave non-native coverage incomplete. The state root
does not prove that a hint list includes every holder. Neither v3 nor v4
contains a zero-knowledge proof of execution history.

### Retained history and interrupted imports

Section 5 retains transaction hashes and inclusion heights below the traceable window. Re-exporting a compact database preserves these records. `gettransactionheight` can return an inclusion height even when the original body is unavailable. The native contract's traceability rules still apply.

Before writing state, the importer checks adjacent headers in sections 5 and 7 using the live node's rules for version progression, primary index, height, parent hash and timestamp. The first header after a gap can be checked against the recorded parent hash, but the omitted parent's timestamp and version are unavailable.

The columnar headers omit witnesses. For a version-1 cutoff, the importer keeps the invocation on the cutoff header and restores the verified script at the version transition or first header signed by the new committee. If that transition predates the retained window, the first header with a known signer supplies the script for subsequent verification. With only the cutoff available, the cutoff itself supplies the script. This compact history cannot reproduce all original witnesses.

Retry an interrupted import explicitly with the same NCSP source, network
and original databases. The node checks the [recovery marker](fast-sync.md#what-happens-on-boot)
before clearing unfinished data and rebuilding it. Older one-byte markers
require empty plugin stores. A completed, nonempty chain remains ineligible
for replacement.

## Operator commands

Use a build with MDBX support, a stopped source and a new destination.
The examples assume MainNet and `neo-node` on `PATH`. Choose **one** export.
Without a second store, the local height must be above genesis and becomes
both cutoff and tip.

```bash
neo-node --network mainnet --storage ./data/mainnet --export-ncsp ./chain-v3.ncsp
```

For a replay tail, use a cutoff store stopped at height `C > 0` and a store
on the same chain containing all full blocks `C+1` through `H`. The example
assumes two source working directories named `cutoff` and `tip`. Omit
`--export-ncsp-tokens-storage` if no cutoff TokensTracker store is available.
When supplied, this must be the resolved tracker store at `C`. The MainNet
example uses the default plugin root under the cutoff working directory.

```bash
neo-node --network mainnet --storage ./tip/data/mainnet \
  --export-ncsp ./chain-v3.ncsp \
  --export-ncsp-cutoff-storage ./cutoff/data/mainnet \
  --export-ncsp-tokens-storage ./cutoff/data/Plugins/TokensTracker/TokensBalanceData_334F454E
```

The default `H` is the tip store's current height. For an earlier `H`, use
`--export-ncsp-range "0..=$H"` with a separate cutoff store and a persisted
state root at `H` in the tip store. `--export-ncsp-traceable-window` cannot
reduce the network's `MaxTraceableBlocks` requirement. A pending Oracle
callback can require an earlier start.

[Sign the finished package](ncsp-signing.md) on the signing host, then
transfer `chain-v3.ncsp` and `chain-v3.ncsp.sig`. In the destination's
working directory, first create [`indexes.toml`](#pairing-with-bounded-stateful-indexing)
as shown below. Use an independently obtained operator key in `operator.pub`
and a reference RPC that can serve the required heights. Replace the example
loopback endpoint with the actual reference address.

```bash
export NEO_NCSP_ML_DSA_PUBKEY="$(cat ./operator.pub)"
export NEO_NCSP_STATE_ROOT_RPC="http://127.0.0.1:30332"
neo-node --network mainnet --role full --config ./indexes.toml \
  --storage ./data/fresh --import-ncsp ./chain-v3.ncsp --import-only
```

For an additional tip pin, append `--trusted-state-root "${H}:${ROOT}"`
using the package tip height and its independently known 64-digit hex root.
The pin leaves the RPC checks in force. On success, start with the same
network, profile and stores, omitting `--import-ncsp` and `--import-only`.

## Pairing with bounded stateful indexing

For the destination example above, save the following as `indexes.toml`
**before import**. Make sure the working directory and `NEO_PLUGINS_DIR`
do not point to existing indexes. To retain one million locally executed
blocks at import, the package must contain at least that many tail blocks.
The per-account cap below can shorten transfer history further.

```toml
[state_service]
enabled = true

[application_logs]
enabled = true
retention_blocks = 1000000

[tokens_tracker]
enabled = true
enabled_trackers = ["NEP-11", "NEP-17"]
track_history = true
retention_blocks = 1000000
# Per account and direction. Zero removes this cap on retained transfers.
max_transfers_per_account = 10
```

Changing retention later cannot create pre-cutoff receipts, old transfers,
missing witnesses or historical trie nodes. Never infer a transaction's
execution outcome from its inclusion height alone.

## Verification tests

The fixtures in `neo-node/src/sync/ncsp/tests.rs` exercise local chains.

- `ncsp_v3_stateful_fast_sync_matches_full_replay_for_logs_tracker_and_state_root` compares a replayed tail with execution from genesis for the fixture's ApplicationLogs, TokensTracker and StateRoot.
- `ncsp_v3_section6_zero_trust_neovm_verifies_custom_nep17_and_discards_fake_hints` deploys a custom NEP-17 contract and checks valid and incorrect holder hints.
- Separate cases exercise altered tail blocks, bad witnesses, trailing bytes, nonempty destinations and script omission on version-1 headers. These synthetic tests do not establish the availability of a published catalog or reference RPC.
