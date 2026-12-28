# Run the bounded TLA+ quorum checks

The [model](../../formal/consensus/model/neo_dbft_complete.tla) covers a
single height and view with honest votes globally visible. Real networking,
restarts and multiple views require separate tests. See the
[private network guide](../DEVNET.md) and [recovery review](../CONSENSUS_RECOVERY_REVIEW.md).

Use Bash, Java 21 and the checksum-verified `.tools/tla2tools.jar` from the
[workflow](../../.github/workflows/formal-verification.yml). Run from the
repository root. Set `TLA2TOOLS_JAR` if the verified JAR lives elsewhere.

```bash
bash formal/ci/test_run_tlc_ci.sh
ARTIFACT_DIR=reports/tlc-run-1 bash formal/ci/run_tlc_ci.sh
```

The first command checks the driver's handling of synthetic results. The
second runs TLC. Choose a new `ARTIFACT_DIR` for each run. The
[driver](../../formal/ci/run_tlc_ci.sh) refuses an existing directory and
keeps copies of its inputs, checksums, logs, exit codes and `summary.txt`.

The three configurations `tlc_neo_4f1.cfg`, `tlc_neo_7f2.cfg` and
`tlc_neo_3f1_M3.cfg` must each complete the bounded search. A fourth run
adds `NoFinalization` to a copy of the four-member configuration. That run
must return TLC exit 12 with a completed counterexample naming the invariant
and a finalization step. A tool error cannot substitute for that evidence.
The driver itself returns zero only when all four checks pass.

The earlier [Docker exercise](../archive/formal-verification/TLAPLUS-RUN-GUIDE.md)
and [manual exercise](../archive/formal-verification/TLAPLUS-MANUAL-RUN-GUIDE.md)
used different models.
