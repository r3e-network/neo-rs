# Benchmark Regression Testing

Use the [benchmark runner](../scripts/bench-regression.sh) from a source
checkout with Bash, Python 3.11 or newer and the
[workspace toolchain](TOOLCHAIN.md). Keep the same machine, input,
compiler, features and background load for each comparison.

## Run the short check

```bash
bash scripts/bench-regression.sh --gate
```

The runner measures `mpt_state_root` and `native_contracts` twice on the
**same revision**. It records the first pass under Criterion's `gatebase`
name and compares the second pass against it. This checks repeatability
on the current machine. To compare two commits, record a separate
baseline on the first commit as described below.

The [benchmark workflow](../.github/workflows/benchmark-regression.yml)
runs on manual dispatch. It runs the short check in a single job with a
15-minute timeout and uploads `benchmark-results/` and `target/criterion/`
as the `benchmark-results` artifact when available. The repository's Actions
retention policy controls expiration. Download the artifact while it is
available if you need it for a later comparison. A timeout leaves the
comparison incomplete.

## Compare revisions locally

1. In a clean checkout at the reference revision, record the enabled Criterion targets.
2. Select the candidate revision in the same checkout, preserving
   `benchmark-results/baseline/` and the build settings.
3. Run the comparison, then inspect `benchmark-results/regression-report.json`.

```bash
# Reference revision
bash scripts/bench-regression.sh --save-baseline

# Candidate revision
bash scripts/bench-regression.sh --compare
```

The full run discovers workspace `[[bench]]` entries with `harness = false`
whose required features are enabled. Run optional targets such as
`mdbx_persistence` separately with the feature shown below.
Use a dedicated checkout for each comparison. The runner directs Criterion
to `target/criterion` in that checkout, including when the Cargo build cache
lives elsewhere. Both `--gate` and `--compare` require at least one new
measurement per target. Each measured case must write both
`new/estimates.json` and `change/estimates.json` during that target's
comparison. Estimates restored from a previous run cannot fill a gap.

## Interpret results

The [analyzer](../scripts/analyze-bench.py) reads Criterion's mean changes.
The default percentage threshold is **20%**. When the current mean also
allows an absolute comparison, changes below **10,000 ns** are classified
as unchanged. A qualifying slowdown appears in `regressions`, a qualifying
speedup in `improvements`, and smaller changes in `no_change`.

Set `--threshold` or `REGRESSION_THRESHOLD` for the percentage and
`REGRESSION_MIN_ABS_NS` for the absolute floor. Keep the same settings
across runs. For example, to use a 10% threshold for a full comparison,
run `bash scripts/bench-regression.sh --compare --threshold 10`.

Check the command exit status before using the report. An incomplete run
can leave an older report on disk. A missing baseline, missing estimates
or an analyzer error fails the command. The standalone analyzer includes
timestamps equal to `--changed-since`. Its exit codes are 0 for a pass, 1
for a regression and 2 for an inconclusive comparison. Repeat an unexpected
result under comparable conditions and use [profiling](profiling.md)
to locate the cost.

## Run one target

```bash
cargo bench --locked -p neo-benches --bench vm_execution
cargo bench --locked -p neo-primitives --bench serialization
cargo bench --locked -p neo-cryptography --bench crypto_ops
cargo bench --locked -p neo-benches --features mdbx --bench mdbx_persistence
```

See the [benchmark manifest](../benches-package/Cargo.toml) and
[benchmark sources](../benches-package/benches/). To add a target, register
the file in its crate's `Cargo.toml` with `harness = false`, verify that it
writes Criterion estimates, then include it in the full baseline. The short
check has a separate explicit list in the runner.

## References

- [Criterion.rs documentation](https://bheisler.github.io/criterion.rs/book/)
- [Rust Performance Book](https://nnethercote.github.io/perf-book/)
- [Benchmarking best practices](https://easyperf.net/blog/)
