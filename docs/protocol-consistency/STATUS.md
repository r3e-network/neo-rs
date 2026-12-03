# Protocol consistency status

Updated: 2026-11-22

## Contiguous persisted-root sweep (2026-11-20) — authoritative range evidence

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

The authoritative lane is now the in-import gate: `neo-node --import-acc` with
`NEO_REFERENCE_ROOTS_PATH=data/reference_stateroots.jsonl` and
`NEO_REQUIRE_REFERENCE_ROOTS=1`. Every height is compared against the C# root and
the import aborts at the first mismatch or missing reference row.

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

**Status: not passed.** The last full compare stopped at height 44538 (see below);
`docs/protocol-consistency/reports/` holds no completed applog journal. This lane
(not state roots) is the main remaining gap to a behaviour-level equivalence claim.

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
| L3 contiguous Rust↔C# `[0, H]` | **Persisted-root sweep PASS [0, 13,141,250]** (offline, read-only DB, 0 mismatches; `reports/mainnet-replay-root-sweep`). Fresh in-import / two-RPC provenance and tip catch-up still pending |
| L4 continuous tip validation | Tooling exists; needs tip catch-up |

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

1. **Behaviour lane** — fail-closed `compare-applogs` over the full replayed range (last stopped at 44538); commit the journal under `docs/protocol-consistency/reports/`.
2. **Fresh provenance + tip catch-up** — the sweep is offline persisted-root equality; re-run the in-import gate / two-RPC compare and extend `H` to the live tip (L4).
3. **Post-Huyao activation** — the testnet preset carries `hf_huyao = 21,560,000` (the height every T5 seed reports on Neo 3.11.3; the fork activates on T5 a few thousand blocks after 21,512,871). The mainnet preset keeps `hf_huyao = None` until the MainNet seeds (3.10.2) publish a height. The replayed range is still pre-Huyao, so the dynamic-pricing path has yet to be replay-verified on-chain once T5 crosses the height.
4. **Exact-vector CI gate** — `.github/workflows/compatibility-v3101.yml` is disabled and has never passed (`NEO_EXECUTION_SPECS_REF` unset; upstream specs repo has no v3.10.1 tag). The new `neo-vm/tests/vm_vector_regression.rs` provides an always-on Rust-side corpus gate; the authoritative C# per-vector lane remains `scripts/vm-diff.py` + `tools/csharp-vm-runner`.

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
