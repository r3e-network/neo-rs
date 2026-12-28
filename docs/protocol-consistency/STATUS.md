# Protocol consistency status

Updated: 2026-12-23

## Contiguous persisted-root sweep (2026-12-23) — authoritative range evidence

**Verdict: PASS.** The offline state-root sweep compared every persisted root in
`data/mainnet-fullsync` against C# `getstateroot` values through the live tip
available at stop time, with zero mismatches and exit code 0.

| Item | Value |
|------|-------|
| Report | `reports/mainnet-full-height-20261223/summary.md` + `sweep-0-15950486.json` |
| Tool | `state-root-sweep` (`tools/state-root-diff`), release build, Rust 1.100.0 |
| Database | `data/mainnet-fullsync`, opened **read-only** (`mutation_options=none`) |
| Reference | `data/reference_stateroots_to_tip.jsonl` (15,950,487 C# rows) |
| Range | **[0, 15950486] inclusive** — 15,950,487 heights |
| Result | 15,950,487 compared / 15,950,487 matched / **0 mismatches**; 0 missing local, 0 missing reference, 0 decode errors; first mismatch: none |
| Exit | sweep 0; `sweep_complete=true` |

The store was already synced through `15929943`. This run downloaded the missing
C# roots, caught the node up over P2P with `--state-root`, then compared every
height. **Tip-level state-root equality is proven for `[0, 15950486]`.** The live
network continues past that height. This is still not a 100% protocol claim:
the application-log lane remains open.

## Differential catch-up (2026-12-23 afternoon)

**Verdict: state roots PASS through `15950967`.** Follow-up sweeps, two-RPC
compares, live application logs, tip StateService checks, and the isolated
C# v3.11.6 parity suite found no divergence. Fresh receipt replay **PASS
`[0, 44538]`**.

| Lane | Range | Result |
|------|-------|--------|
| Persisted-root catch-up | `[15950487, 15950967]` | PASS, 481 / 481; combined claim `[0, 15950967]` |
| Two-RPC `getstateroot` | `[15950487, 15950967]` | PASS |
| Live `getapplicationlog` | `[15950656, 15950967]` | PASS |
| Tip `findstates` / `getstate` / `verifyproof` | tip `15950842` | PASS; proof bytes differ, cross-verify succeeds |
| `run_parity_suite.py --suite all --release` | isolated vectors | PASS, 10,147 / 0; coverage 196/196, 43/43, 130/130 |
| Fresh receipt replay | `[0, 44538]` | PASS, 44,539 blocks / 1,589 txs / 90,667 receipts |

Campaign record: `reports/mainnet-diff-20261223/summary.md`.

## Contiguous persisted-root sweep (2026-11-20) — historical range evidence

**Verdict: PASS.** The offline state-root sweep compared every persisted root in
the completed MainNet replay DB against the C# reference file over the full ACC
input range, with zero mismatches and exit code 0.

| Item | Value |
|------|-------|
| Report | `reports/mainnet-replay-root-sweep/summary.md` + `result.json` |
| Tool | `state-root-sweep` (`tools/state-root-diff`), release build, Rust 1.99.1 MSVC |
| Database | `data/mainnet-replay-fresh`, opened **read-only** (`mutation_options=none`) |
| Reference | `data/reference_stateroots.jsonl` (13,150,241 rows; 8,990 above the range end ignored) |
| Range | **[0, 13,141,250] inclusive** — 13,141,251 heights |
| Result | 13,141,251 compared / 13,141,251 matched / **0 mismatches**; 0 missing local, 0 missing reference, 0 decode errors; first mismatch: none |
| Exit | release build 0; sweep 0; `sweep_complete=true` |

**Scope caveat (from the report itself):** this establishes equality of the
*persisted* roots against the supplied reference file. It is an offline,
read-only comparison — **not** a fresh in-import re-execution and **not** a
two-RPC-node provenance check. No node was started and no RPC queries were made.
The range ends at the ACC input tip (13,141,250), **below the live network tip**,
so this is a verified contiguous `[0, H]`, not L3-to-tip / L4.

This sweep **supersedes** the dense in-import campaign status below and retires
the previously-open single-height divergences (see "Retired divergences").

## Live sync verification (historical sparse L2)

Updated: 2026-09-10T02:03:56.369919+00:00

- Local neo-rs tip (approx): `1528989`
- Note: PASS: 230 goldens <= tip 1528989 match committed C# checkpoints (sparse L2 evidence; not contiguous L3)

Auto-updated by `scripts/monitor-golden-compare-while-sync.py`.

## Dense in-import campaign (2026-10-28) — historical, superseded

> Superseded by the 2026-11-20 persisted-root sweep above. Kept for provenance.

The October 2026 run used `neo-node --import-acc` with
`NEO_REFERENCE_ROOTS_PATH=data/reference_stateroots.jsonl` and
`NEO_REQUIRE_REFERENCE_ROOTS=1`. That build required a matching C# root at
every imported height. Current `neo-node` builds do
not read those variables. See [MainNet ACC imports](../PROTOCOL_CONSISTENCY.md#mainnet-acc-imports)
for the strict import failure observed at height 5,209 and the current
offline comparison procedure.

| Item | Value |
|------|-------|
| Binary | `neo-node` built from clean worktree at `9ebbf0e4`, `--release --features full`, SHA-256 `E463ACD1FD0B47CE4032F9227822F4DF552E5E212C44D9DD664E3A3F3CB9C60E` |
| Input | `data/bootstrap/chain.0.acc` (heights 0..=13,141,250) |
| Reference | `data/reference_stateroots.jsonl` (C# roots 0..=13,150,240) |
| Mode | `--state-root --state-root-full-state`, fresh `data/dense-campaign-20261028` |
| Logs | `logs/dense-campaign-9ebbf0e4.err.log` and, after the reboot, `logs/dense-campaign-9ebbf0e4-resume.err.log` |
| Precondition gate | PASS for 0..=13,141,250: every height present, zero missing/duplicate/malformed (8,990 rows above the range are ignored) |
| Report | `outputs/dense-campaign-9ebbf0e4-report.json`, written by `scripts/mainnet_gate_report.py` when the import exits; only `status=clean` supports a claim |
| Status | **Resumed after a host reboot at 2026-10-29 06:39 +08.** The last disk-verified flush was height 780,000 (chain and state root index). Resume opened at `local_height=780000` and matched the C# root again at 785,000. No `[0, H]` claim until the import exits 0 at the ACC tip. |

## Behaviour lane (application logs) — OPEN

**Status: not passed for the full historical range.** Live logs match C# for
`[15950656, 15950967]` after ApplicationLogs was enabled on the synced store.
Fresh receipt replay **PASS `[0, 44538]`** (44,539 blocks, 1,589 transactions,
90,667 receipts, 0 mismatches). Heights `[44539, 15950655]` still have no local
ApplicationLogs and no receipt replay. The previous full compare stopped at
height 44538 (see below).

`compare-applogs` is in `scripts/verify-protocol-consistency.py`. The first import
(blocks 0..=300,000) stored no logs: `.acc` import enables fast sync, and
`ApplicationLogsService` did not opt in, so its committing handler never ran.
The empty store was confirmed after the reboot (`getapplicationlog` returned
unknown hash; the log DB had no SST files). The handler now opts in and import
checkpoints flush its store. The fresh import of blocks 1..=300,000 finished at
2026-10-29 09:22 +08 with `state_root_index` 300,000. The first compare stopped
at height 0 because genesis was persisted before ApplicationLogs was registered.
Genesis is now persisted after the plugin is registered. OnPersist and
PostPersist `vmstate` was stored as `BREAK` and rewritten to `HALT` (300,001
block logs). Genesis OnPersist was still short of C#: native `Deploy` events
were dropped when the engine had no transaction, and the NEO mint notification
was emitted before those deploys because initialization ran at engine
construction. Both are fixed. Height 0 and height 105 match C#. The full
0..=300,000 compare stopped at height 44538: the transaction fault text still
carried the Rust `System.Contract.Call` wrapper
(`Method 'pause' ... UInt160(0x...)`) instead of the C# sentence
(`Method "pause" ... 0x...`). New logs store the C# sentence. A store written
before that change needs `NEO_REWRITE_GAS_EXCEPTION=1` before the height can
match. The range is not a pass until the journal covers every height.

Found while starting the campaign:

- **Pruning-mode trie corruption (fixed in `9ebbf0e4`).** With `full_state = false`,
  the process-wide MPT node cache returned stale reference counts, so a node still
  referenced by another parent was deleted. MainNet import aborted at block 105
  (`unable to resolve hash during trie put`) after roots 0..=104 matched C#. Root
  hashes were never wrong, but any pruning node would halt. Regression test:
  `test_shared_leaf_survives_pruning_across_tries`. MainNet check: a pruning-mode
  import with the fixed binary matched every C# root for 0..=200,000.
- **`--state-root` ignored `full_state = true` from config (fixed in `55174e48`).**

## Claim language (current)

**Do not claim tip-level / 100% MainNet protocol equivalence.**

What is true today:

| Layer | Status |
|-------|--------|
| L0/L1 vectors & block-byte compliance tests | Present in repo / CI; VM differential corpus now has an always-on `cargo test` gate (`neo-vm/tests/vm_vector_regression.rs`: 99 diff + 708 chain vectors, pinned census, determinism) |
| L2 C# golden state-root checkpoints | Committed: `tests/fixtures/protocol_consistency/csharp_stateroot_goldens.jsonl` (230 heights) |
| L2 online golden drift check | `python scripts/verify-protocol-consistency.py verify-goldens-online` |
| L2 sparse local vs goldens while syncing | In progress — all goldens ≤ current tip matched |
| L3 contiguous Rust↔C# `[0, H]` | **Persisted-root sweep PASS [0, 15,950,967]** (offline, read-only DB, 0 mismatches). Two-RPC provenance for the tip gap `[15950487, 15950967]` also passed |
| L4 continuous tip validation | Tooling exists; live tip continues past `15950967` |

## Retired divergences (matched in the 2026-11-20 sweep)

The previously-open single-height divergences all lie inside [0, 13,141,250] and
**matched the C# reference** in the full-range persisted-root sweep (0 mismatches):

| Height | Former note | Current evidence |
|--------|-------------|------------------|
| 5107 | `CommitteeInfoContract.setInfo` expected-stop | Matched in sweep |
| 21373 | GasToken fee-burn expected-stop | Matched in sweep |
| 980196 | Multi pending `onNEP17Payment` chained `calling_context` broke `CalledByEntry` (fix I3-01; unit regression `pending_native_callbacks_share_native_invoke_calling_context`) | Matched in sweep |
| 1465790 | Documented Rust≠C# root in repro header | Matched in sweep |

The in-tree reproducers (`neo-core/tests/mainnet_block_*_repro.rs`,
`mainnet_state_roots_vs_csharp.rs`) were **removed** with the `neo-core` crate
deletion; the contiguous sweep is now the authoritative range evidence. The
remaining blockers to a *tip-level / 100%* claim are no longer these heights but
the open lanes below (behaviour compare, fresh provenance, tip catch-up,
post-Huyao activation).

## Remaining gaps to a tip-level / 100% claim

The contiguous state-root range is verified; a policy-grade "100% to tip" claim
(`docs/PROTOCOL_CONSISTENCY.md`) still requires closing these lanes:

1. **Behaviour lane** — receipt replay **PASS `[0, 44538]`**. Live logs match for `[15950656, 15950967]`. Historical receipts / application logs for `[44539, 15950655]` are still open.
2. **Tip catch-up** — persisted roots and two-RPC compares currently stop at `15950967`. The live network continues past that height.
3. **Historical StateService proofs** — the live store is pruning mode, so `findstates` against old roots returns `Unknown state root`. Tip values match C#.
4. **Post-Huyao activation** — MainNet `hf_huyao = 15,990,000`. The verified range is still pre-Huyao, so the on-chain dynamic-pricing path is not yet replay-verified.
5. **Exact-vector CI gate** — `neo-vm/tests/vm_vector_regression.rs` provides an always-on Rust-side corpus gate in `ci.yml`; the 2026-12-23 `tools/parity-oracle` suite passed 10,147 / 10,147.

## How to raise the claimable `H`

1. Keep syncing neo-rs MainNet with StateService full state (running under WSL).
2. Sparse check while syncing:

```bash
python scripts/verify-protocol-consistency.py compare-goldens \
  --local http://127.0.0.1:10332
```

3. Fail-closed contiguous compare:

```bash
python scripts/verify-protocol-consistency.py compare-rpc \
  --local http://127.0.0.1:10332 \
  --reference http://seed1.neo.org:10332 \
  --start 0 --end <local_height>
```

4. On first mismatch: stop; open/fix reproducer; re-sync from last good height; repeat.
5. Attach the JSON report under `docs/protocol-consistency/reports/` and update this file with the new `[0, H]`.

## Authoritative policy

See `docs/PROTOCOL_CONSISTENCY.md`.
