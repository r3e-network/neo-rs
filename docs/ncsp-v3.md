# NCSP v3 verifiable stateful fast sync

`NCSP v3` (`version = 3`) is the sole NCSP package format in `neo-rs`. It supports both pure single-store state snapshots (`cutoff_height == tip_height`, zero tail blocks) and two-store stateful fast sync (`cutoff_height < tip_height`) so nodes running `ApplicationLogs`, `TokensTracker`, and `StateService` can bootstrap rapidly without trusting off-chain index payloads.

Instead of shipping untrusted execution logs or token balances, an `NCSP v3` package combines:

- a cryptographically verified cutoff state snapshot at `cutoff_height`,
- optional untrusted Section 6 non-native NEP-17/NEP-11 holder hints (addresses and contract hashes only — zero amounts), and
- optional full replayable tail blocks `cutoff_height + 1 ..= tip_height` (Section 7) executed locally through `NeoSystem` to produce authentic `ApplicationLogs`, `TokensTracker` balances and recent transfer history, and the final tip `StateRoot`.

`--import-ncsp` and `--fast-sync` verify `version = 3` from the file header (rejecting legacy `v1`/`v2` files). Source layout is listed in [ncsp-modules.md](ncsp-modules.md).

## Package layout

| Section | Contents |
| --- | --- |
| Header | `NCSP` magic, version `3`, manifest lengths, SHA-256 prefix of the compressed manifest |
| Section 1 (`NcspV3Manifest`) | Network magic, genesis hash, `cutoff_height`, `cutoff_header`, `cutoff_state_root` anchor + witness, `tip_height`, `tip_header`, `tip_state_root` anchor + witness, `anchor_window_start`, `window_prev_hash`, and entry/hint/tail counts |
| Section 4 | Active plain contract key/value pairs at `cutoff_height` (excluding `LedgerContract` `-4` and `StateService` `i32::MIN`), strictly ascending, prefix-delta + Zstd frames |
| Section 5 | Columnar genesis and traceable-window headers (`anchor_window_start..=cutoff_height`), unsigned window transactions, historical transaction hashes below the window, and conflict stubs |
| Section 6 | Optional untrusted non-native NEP-17/NEP-11 holder hints (`(standard, asset_hash, account_hash)` tuples with zero amounts) |
| Section 7 | Full replayable blocks for `cutoff_height + 1 ..= tip_height` in Zstd-compressed frames |

## Four-phase zero-trust import

1. **Phase 1 — Cryptographic cutoff state bootstrap**: Verifies the detached `ML-DSA-65` `.ncsp.sig` package signature, pinned `--trusted-state-root` (`HEIGHT:ROOT`) when set, cutoff committee `StateRoot` witness, and `cutoff_header` BFT witness. Writes Section 4 plain state, rebuilds the MPT in parallel, asserts `rebuilt_root == manifest.cutoff_state_root`, stages Section 5 ledger anchors, and bootstraps native NEO/GAS balances directly from verified cutoff state.
2. **Phase 2 — Zero-trust non-native token balance proof**: When `TokensTrackerService` is enabled, evaluates every Section 6 holder hint in parallel using NeoVM (`balanceOf` / `ownerOf`) against the verified cutoff state root and cross-checks `totalSupply()`. Forged, zero, or negative hints are discarded; no balance is ever trusted from the package.
3. **Phase 3 — Dual-lane parallel tail replay (`cutoff_height + 1 ..= tip_height`)**: Validates contiguous block indices, parent hash chain, and Merkle roots for every Section 7 block, then executes the tail through `NeoSystem` and the shared `ParallelReplayCoordinator`. This locally produces unforgeable `ApplicationLogs` (respecting `[application_logs] retention_blocks`), live `TokensTracker` balances and bounded transfer history (respecting `[tokens_tracker] retention_blocks` and `max_transfers_per_account`), and online `StateRoot` progression.
4. **Phase 4 — Final tip cryptographic seal**: Asserts that locally executed `StateRoot(tip_height)` equals `manifest.tip_state_root.root_hash` byte-for-byte, verifies the tip committee `StateRoot` witness and `tip_header` BFT witness against the live validator set, persists the validated `StateRoot` witness (`PREFIX_VALIDATED_STATE_ROOT`), and durably flushes all stores.

Any signature failure, witness mismatch, truncated/trailing byte after `TAG_EOF`, broken tail hash chain, or tip state-root mismatch fails closed.

### Retained history and interrupted imports

Section 5 retains transaction hashes and inclusion heights below the traceable window. Re-exporting a compact database preserves these records. `gettransactionheight` can return an inclusion height even when the original body is unavailable. The native contract's traceability rules still apply.

Before writing state, the importer checks adjacent headers in sections 5 and 7 using the live node's rules for version progression, primary index, height, parent hash and timestamp. The first header after a gap can be checked against the recorded parent hash, but the omitted parent's timestamp and version are unavailable.

The columnar headers omit witnesses. For a version-1 cutoff, the importer keeps the invocation on the cutoff header and restores the verified script at the version transition or first header signed by the new committee. If that transition predates the retained window, the first header with a known signer supplies the script for subsequent verification. With only the cutoff available, the cutoff itself supplies the script. This compact history cannot reproduce all original witnesses.

When retrying an interrupted import, the node clears the unfinished ledger, application logs, token indexes and state reads under the import marker before rebuilding them. A completed, nonempty chain remains ineligible for replacement.

## Operator commands

Export a single-store `NCSP v3` state snapshot (`cutoff_height == tip_height`, zero tail blocks):

```bash
neo-node --storage ./data/mainnet --export-ncsp ./chain.ncsp
```

Export a two-store stateful `NCSP v3` package from a cutoff store (at `cutoff_height`), a tip store (at `>= tip_height`), and an optional cutoff `TokensTracker` store (for Section 6 holder hints; amounts are stripped during export):

```bash
neo-node \
  --storage ./data/mainnet-tip \
  --export-ncsp ./chain-v3.ncsp \
  --export-ncsp-cutoff-storage ./data/mainnet-cutoff \
  --export-ncsp-tokens-storage ./data/mainnet-cutoff/TokensBalanceData_334F454E
```

Sign the finished package with `ML-DSA-65` (see [ncsp-signing.md](ncsp-signing.md)):

```bash
neo-node ncsp sign \
  --key ./keys/ncsp-signer.json \
  --password-file ./keys/ncsp-signer.pass \
  --package ./chain-v3.ncsp
```

Import into a fresh stateful node (for example with `[application_logs]`, `[tokens_tracker]`, and `[state_service]` enabled):

```bash
neo-node \
  --config ./config.toml \
  --storage ./data/fresh \
  --import-ncsp ./chain-v3.ncsp \
  --trusted-state-root <tip_height>:<64-hex-root> \
  --import-only
```

## Pairing with bounded stateful indexing

Operators running RPC or explorer backends that only need recent execution history can pair `NCSP v3` (setting `tip_height - cutoff_height` to cover the desired window, such as the latest 500,000 or 1,000,000 blocks) with:

```toml
[application_logs]
enabled = true
retention_blocks = 1000000

[tokens_tracker]
enabled = true
enabled_trackers = ["NEP-11", "NEP-17"]
retention_blocks = 1000000
# Optional per-account cap on retained recent transfers per direction (0 = unlimited).
# Current NEP-17/NEP-11 balances are never pruned.
max_transfers_per_account = 10
```

## Verification tests

`neo-node` includes end-to-end `NCSP v3` round-trip and adversarial tests in `neo-node/src/sync/ncsp/tests.rs`:

- `ncsp_v3_stateful_fast_sync_matches_full_replay_for_logs_tracker_and_state_root`: verifies bit-exact parity across `ApplicationLogs`, `TokensTracker` (including `max_transfers_per_account`), and `StateRoot` against full replay from genesis.
- `ncsp_v3_section6_zero_trust_neovm_verifies_custom_nep17_and_discards_fake_hints`: deploys a custom NEP-17 contract and proves valid hints are verified via NeoVM while forged hints are discarded.
- Tampering checks verifying fail-closed rejection on mutated tail blocks, corrupted hints, bad witnesses, and trailing bytes.
