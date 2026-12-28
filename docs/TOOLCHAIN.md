# Rust Toolchain, MSRV, Lints and Compiler Performance Policy

## Overview

neo-rs builds with exactly one pinned stable Rust toolchain. That pin is the
single source of truth for local builds, CI and the Docker image, and it is also
the declared MSRV (`rust-version`). This document records the pin, how it is
enforced, which newer language/library features the codebase adopts, the lint
policy, and the compiler-level performance knobs that have been evaluated.

| Item | Value | Where |
|---|---|---|
| Pinned toolchain | `1.100.0` | `rust-toolchain.toml` |
| MSRV (`rust-version`) | `1.100` | `[workspace.package]` in `Cargo.toml` |
| Edition | `2024` | `[workspace.package]` in `Cargo.toml` |
| Windows host | `x86_64-pc-windows-gnullvm` (LLVM-MinGW) or `x86_64-pc-windows-msvc` | local choice |
| Fuzzing toolchain | `nightly` | `fuzz/rust-toolchain.toml` |
| Docker builder | `rust:1.100.0-bookworm` | `Dockerfile` |

## Why MSRV equals the pinned toolchain

neo-rs ships a node binary; the crates are not consumed as general-purpose
libraries. Keeping MSRV below the pin would require a second CI toolchain and
would forbid the 1.96–1.99 APIs listed below. The dependency tree is not the
constraint: the highest `rust-version` in `Cargo.lock` is 1.88 (`time`).

Raising the pin is a deliberate change: bump `rust-toolchain.toml`,
`rust-version`, the `Dockerfile` base image and the table above in one commit,
then run the verification steps at the end of this document.

## Usage

```bash
# rustup reads rust-toolchain.toml and installs 1.100.0 + rustfmt + clippy on first use.
# Check that `rustc -vV` in the repo reports 1.100.0. If a standalone compiler
# takes precedence, put rustup's bin directory first on PATH.
cargo build --workspace

# Fuzzing: fuzz/rust-toolchain.toml selects nightly automatically.
cd fuzz && cargo fuzz run fuzz_transaction_parse --release

# Forward-compatibility check against whatever "stable" is today.
cargo +stable check --workspace --all-targets --locked

# Deny every warning (Cargo >= 1.97) without invalidating the build cache.
CARGO_BUILD_WARNINGS=deny cargo clippy --workspace --all-targets
```

CI installs the pinned toolchain via `dtolnay/rust-toolchain@master` with
`toolchain: "1.100.0"`; `rust-toolchain.toml` would override any other choice
anyway. The `stable-forward` CI lane deliberately runs `cargo +stable` so a new
stable release that breaks the build is noticed before the pin is moved.

## GitHub Actions runners

The workflows use JavaScript actions built for Node.js 24. Keep the
`neo-mainnet-data` self-hosted runner up to date. The
[checkout action](https://github.com/actions/checkout#whats-new) requires
runner 2.327.1 or later for this workflow. The runner supplies the action
runtime independently of the `node` executable used by browser client tests.

When upgrading an action, check `runs.using` in its published `action.yml`
and follow nested `uses` entries for composite actions. Keep the default
archive and extraction behavior for the private network and release jobs.
The release job merges the downloaded archives and checksums into one directory.

## Cargo manifest lints

Cargo 1.100 introduced its own lint namespace (`cargo::…`) configurable through
`[workspace.lints.cargo]`. The built-in `unused_dependencies` check only observes
the feature/target combination being built, so dependencies used solely by an
optional feature or a non-default target read as unused; the workspace keeps it
`allow` (advisory) until the check is feature-aware, instead of letting
`CARGO_BUILD_WARNINGS=deny` fail feature-matrix lanes on false positives.

`CARGO_BUILD_WARNINGS=deny` also promotes Cargo's manifest-level warnings, so a
warning cannot be silenced with an `allow` lint entry. The workspace-level
`unused workspace dependency` diagnostic (a `[workspace.dependencies]` hoist no
member references) therefore fails the gate; such entries are dead config and
must be deleted, not allowed. When adding a hoist, reference it from a member
manifest in the same change, or the CI clippy gate turns red.

## Lint policy

All workspace members inherit `[workspace.lints]` through
`[lints] workspace = true`. Before this policy existed, the workspace lint table
was defined but no crate opted in, so it had no effect.

* The lint table encodes what CI enforces. The allow-list that used to live on
  the CI `cargo clippy` command line (`type_complexity`, `too_many_arguments`,
  …) now lives in `Cargo.toml`, so local runs and CI agree.
* Safety invariants are enforced at compile time: pure-safe crates declare
  `#![forbid(unsafe_code)]`, crates with audited FFI/OS boundaries declare
  `#![deny(unsafe_code)]`, `[workspace.lints.rust]` sets
  `unsafe_op_in_unsafe_fn = "deny"`, and `[workspace.lints.clippy]` enforces
  `undocumented_unsafe_blocks = "warn"`.
* `clippy::pedantic` is not enabled as a group. It produced thousands of
  warnings with low signal for this codebase; instead, 40+ high-signal
  idiomatic Rust 2024 lints (including `manual_let_else`,
  `iter_without_into_iter`, `map_unwrap_or`, `explicit_iter_loop`,
  `implicit_clone`, `redundant_closure_for_method_calls`,
  `uninlined_format_args`, `unnested_or_patterns`, `unused_async`,
  `semicolon_if_nothing_returned`, `verbose_bit_mask`,
  `no_effect_underscore_binding`, and `dbg_macro`/`todo` guards) are enabled
  individually, alongside `unused_import_braces` and `trivial_numeric_casts`.
* CI denies warnings with `CARGO_BUILD_WARNINGS=deny` (Cargo 1.97+) instead of
  `RUSTFLAGS=-Dwarnings`, which keeps the build cache valid.

## Adopted language and library features

| Since | Feature | Adoption rule |
|---|---|---|
| 1.65 | `let … else` | Required for early-return destructuring (`clippy::manual_let_else`). |
| 1.88 (edition 2024) | let chains (`if let A = x && let B = y`) | Preferred over nested `if let` (`clippy::collapsible_if`). |
| 1.96 | `assert_matches!` / `debug_assert_matches!` | Preferred over `assert!(matches!(..))`. Not in the prelude; the codebase invokes it as `std::assert_matches!(..)`. The matched value must implement `Debug`. |
| 1.99 | `Atomic*::update` | Replaces the deprecated `fetch_update` when the closure is infallible (`try_update` otherwise). |
| 1.96 | `core::range::Range` (`Copy`) | Allowed for stored spans; public APIs keep `impl RangeBounds`. |
| 1.98 | `{integer}::format_into(&mut NumBuffer)` | Use when profiling shows integer-to-text on a hot path. Today none qualifies: RPC/JSON numbers go through `serde_json` (`itoa`/`ryu`). |
| 1.99 | `Box::into_non_null`, `Vec::into_parts` | Preferred over raw-pointer round trips in `unsafe` code. |

Explicitly **not** adopted:

* `f32/f64::algebraic_*` (1.98). Results are non-deterministic by design, which
  is incompatible with consensus-critical code. No consensus path uses floats.
* Replacing intentionally permanent `Box::leak` calls. The 1.99 guidance is
  against leak-then-free round trips.

## Compiler-level performance

Release builds already use `lto = "fat"`, `codegen-units = 1`,
`panic = "unwind"` (preserving production panic-isolation barriers such as
`catch_unwind` in RPC, `TransactionRouter`, and `WorkerPanicGuard`),
`debug = "line-tables-only"`, and `neo-node` uses mimalloc. The table below
lists the remaining knobs and their status. Measured numbers live in
[`performance-baselines.md`](performance-baselines.md#toolchain-and-target-cpu).

| Knob | Status | Notes |
|---|---|---|
| Toolchain 1.95 → 1.99 | Adopted | Same host, geomean −2.7%. VM stack `push/pop` −51%. |
| v0 symbol mangling (1.97 default) | Adopted automatically | Readable generic symbols in pprof/flamegraphs. |
| `-C target-cpu=x86-64-v3` | Opt-in only | Same host, geomean +0.8% (slower). Binary fails on CPUs without AVX2/BMI2. Never a default. |
| PGO | Opt-in script | MSVC host, geomean −4.5% vs 1.95 and about −1.6% beyond plain 1.99. In-sample: the benches were the training run. |
| Build parallelism | Default (all cores) | `.cargo/config.toml` no longer caps `jobs`; use `CARGO_BUILD_JOBS=N` on memory-constrained machines. |

### Opt-in CPU-specific build

```bash
RUSTFLAGS="-C target-cpu=x86-64-v3" cargo build --release -p neo-node --features full
```

Integer and hashing code is bit-for-bit identical across `target-cpu`
settings; only instruction selection changes. Only use this when the deployment
fleet is known to support x86-64-v3.

### Profile-guided optimisation

```bash
scripts/pgo-build.sh            # instrument -> train on benches -> merge -> optimised build
PGO_TRAIN_CMD="..." scripts/pgo-build.sh   # custom training workload, e.g. a mainnet replay
```

Requires the `llvm-tools` rustup component (the script installs it). The
optimised binary is written to `target/pgo/release/neo-node` (or the profile
directory configured by the script).

On Windows, run it with the MSVC host (`RUSTUP_TOOLCHAIN=1.100.0-x86_64-pc-windows-msvc`).
On `x86_64-pc-windows-gnullvm` the instrumented binaries crash during training
(exit 139 in the `hashing` suite, observed with 1.99.1). Linux is unaffected.

## Verification

A toolchain change is complete when all of the following pass on the new pin:

1. `cargo fmt --all --check`
2. `CARGO_BUILD_WARNINGS=deny cargo clippy --workspace --all-targets --locked`
3. `cargo test --workspace --locked`
4. `cargo check --locked -p neo-node --features full,tee,hsm`
5. `cargo +stable check --workspace --all-targets --locked` (forward compatibility)
