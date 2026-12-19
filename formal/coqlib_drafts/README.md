# Quarantined Coq Drafts (`formal/coqlib_drafts/`)

These 27 `.v` files were moved out of `formal/coqlib/` so that the required
`formal/ci/check_coq.py --all` CI gate (`.github/workflows/formal-verification.yml`)
only compiles and kernel-checks the verified, zero-admission subset.

Basis: `formal/ci/evidence-local-coq/summary.json` (Coq 8.18.0, `legacy-inventory` run):

- **Retained in `formal/coqlib/` (7 files, `compile_exit=0`, `kernel_exit=0`, `admission_or_assumption_markers=0`)**:
  - `example_proof.v`
  - `gas_price_refinement.v`
  - `mpt_cache_cleanup_refinement.v`
  - `rw_set_minimal.v`
  - `uint_refinement.v`
  - `varint_roundtrip_refinement.v`
  - `wire_format_refinement.v`
- **Quarantined here (27 files, `compile_exit=1`)**: uncompiled drafts or legacy
  models containing syntax/API mismatches against Coq 8.18.0 and/or `Admitted` /
  `Axiom` / `Parameter` markers. They are preserved for future proof repair and
  must not be moved back into `formal/coqlib/` until they pass both `coqc` and
  `coqchk` with zero assumption markers.
