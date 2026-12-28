# Formal verification tools

Use a source checkout on Linux or [Windows with WSL](../docs/formal-verification/INSTALLATION-GUIDE-WINDOWS.md).
The [manual workflow](../.github/workflows/formal-verification.yml) specifies the
tool versions, checksum and crate features for this revision. The checks run
independently of the node. They require no changes to the machine registry or
the default Rust toolchain.

Run the following GNU Make targets from the repository root. Install the tools
for the selected group first. The Makefile does not install dependencies.

| Command | Prerequisites and scope |
| --- | --- |
| `make -C formal coq-quick` | Python 3, `coqc` and `coqchk`. Check [one model](coqlib/rw_set_minimal.v) to confirm the toolchain works. |
| `make -C formal coq-all` | Run the [Coq driver](ci/check_coq.py) with `--all` for compilation, kernel checks and the assumption-marker inventory. Each run uses fresh copies, including the `coq-force` alias. |
| `make -C formal tla-check` | Bash, Java 21, `sha256sum` and the workflow's checksum-verified `.tools/tla2tools.jar`. Use `TLA2TOOLS_JAR` for an alternate path. This runs the driver tests and the [bounded quorum model](../docs/formal-verification/TLAPLUS-RUN-GUIDE.md). |
| `make -C formal kani-check` | Rust and Kani set up as in the workflow. Run the selected crate harnesses and the [Stateright consensus test](../neo-consensus/tests/stateright_real_service.rs). |
| `make -C formal validate` | Run the full Coq, TLC and Rust groups. Missing tools or failed checks stop the run. |

Coq and TLC write evidence under `reports/formal/<UTC timestamp>/`. To choose
a location, pass `REPORT_DIR=reports/formal/run-1` on the Make command line.
Relative paths start at the repository root. Use a fresh location for each
run. An explicit `ARTIFACT_DIR` overrides the TLC output directory only.
Check the exit status, Coq's `summary.json` and TLC's `summary.txt` alongside the
logs. See the [quick start](../docs/formal-verification/QUICKSTART.md) for
direct commands and the limits of each check.
