# Formal verification

Use a source checkout. The [formal verification workflow](../../.github/workflows/formal-verification.yml)
runs on manual dispatch. Its final job checks the results of three jobs.

| Job | Evidence |
| --- | --- |
| `coq-full` | Compilation, kernel checks and assumption-marker inventory for the checked-in Coq models |
| `tlc-bounded` | [Bounded quorum model](TLAPLUS-RUN-GUIDE.md) and a trace showing that finalization is reachable |
| `kani-production` | Kani checks on selected Rust crate harnesses and the [Stateright consensus test](../../neo-consensus/tests/stateright_real_service.rs) |

The workflow records which models, configurations and harnesses it runs.
Its results apply to those cases. For ledger and receipt comparisons, see
[protocol consistency](../PROTOCOL_CONSISTENCY.md).

## Run the Coq checks locally

From the repository root, use Python 3, `coqc` and `coqchk` on Linux or
[Windows with WSL](INSTALLATION-GUIDE-WINDOWS.md). Use a fresh output path
for each run.

```bash
python3 formal/ci/check_coq.py --all --output reports/formal/full-run
```

The [driver](../../formal/ci/check_coq.py) compiles each model in a
temporary directory. Check the exit code, `summary.json`, and the per-model
compilation and kernel logs. Omitting `--all` selects only
`formal/coqlib/rw_set_minimal.v`.

## Check Rust harnesses

Use the Kani version, setup command and per-crate feature selections from
the workflow. To run the Stateright test on its own, use
`cargo test -p neo-consensus --test stateright_real_service`.

The [older setup plan](../archive/formal-verification/QUICKSTART.md) records
the earlier toolchain and model exercises.
