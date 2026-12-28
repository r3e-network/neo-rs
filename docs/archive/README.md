# Historical documents

These files preserve earlier designs, tool versions and examples. Commands
may refer to a former crate layout, an experimental model or a local setup.
Use the [documentation index](../README.md) for current instructions.

| Historical material | Current reference |
| --- | --- |
| [Cross-client measurements, 26 December 2026](benchmarks-2026-12-26.md) | [Benchmark regression procedure](../BENCHMARK_REGRESSION.md) |
| [Standalone CLI and wallet design](CLI_ARCHITECTURE.md) | [Node CLI](../CLI_USAGE.md) and [wallet operations](../admin-console.md) |
| [Crate naming and publication proposal](CRATE_PUBLICATION.md) | [Workspace manifests](../../Cargo.toml) and [native release process](../RELEASE.md). Publishing to a crate registry is a separate decision. |
| [Early tracing design](TRACING_INSTRUMENTATION.md) | [Logging and tracing](../TRACING_INSTRUMENTATION.md) |
| [Coq exit record from 20 September 2026](https://github.com/r3e-network/neo-rs/blob/748e8ccbc814123702290291fb6d7842e9e79b76/formal/ci/evidence-local-coq-run.exit) | The earlier file recorded exit code 1 without a model name or tool version. Use [per-model results](../../formal/TOOLCHAIN-SETUP.md) for a new run. |
| [Original formal verification plan](formal-verification/QUICKSTART.md) | [Current verification jobs](../formal-verification/QUICKSTART.md) |
| [Windows installation notes](formal-verification/INSTALLATION-GUIDE-WINDOWS.md) | [Windows setup](../formal-verification/INSTALLATION-GUIDE-WINDOWS.md) |
| [Windows and Docker model exercise](formal-verification/TLAPLUS-RUN-GUIDE.md) and [manual TLC exercise](formal-verification/TLAPLUS-MANUAL-RUN-GUIDE.md) | [Bounded quorum model](../formal-verification/TLAPLUS-RUN-GUIDE.md) |

Audit ledgers, benchmark data, protocol comparisons and the original JSON
reports keep their existing paths. See [evidence and historical records](../README.md#evidence-and-historical-records).
