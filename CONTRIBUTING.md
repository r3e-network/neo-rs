# Contributing to neo-rs

Start with the [architecture map](ARCHITECTURE.md), [style guide](docs/STYLE.md)
and [documentation index](docs/README.md). Search existing issues and pull
requests before starting. Discuss large design or protocol changes in an issue
first. For sensitive reports, use the [private reporting process](SECURITY.md).

## Development setup

Install [rustup](https://rustup.rs/) and Git. The repository pins Rust 1.100.0
with rustfmt and Clippy in [rust-toolchain.toml](rust-toolchain.toml).
MDBX and several native dependencies need a C/C++ toolchain and libclang.

- On Debian or Ubuntu install `build-essential clang cmake libclang-dev pkg-config libssl-dev`.
- On macOS install the Xcode command-line tools.
- On Windows use the MSVC toolchain with the C++ workload, CMake and LLVM.
  Set `LIBCLANG_PATH` to the directory containing `libclang.dll` if necessary.
- For the operator and release checks use Python 3.11 or newer, Bash, Git,
  jq and Node.js. Some integration checks also need Docker, PowerShell or
  reference clients. See the [script index](scripts/README.md).

Clone your fork and set the upstream remote once.

```bash
git clone https://github.com/YOUR_USERNAME/neo-rs.git
cd neo-rs
git remote add upstream https://github.com/r3e-network/neo-rs.git
git fetch upstream
git switch -c fix/describe-the-change upstream/main
cargo build --locked
cargo run --locked -p neo-node -- roles
```

## Build features

The default workspace member is `neo-node`. Cargo builds its dependency
closure. Use `--workspace` for the remaining members, including integration
tests and tools. See the [node features](neo-node/Cargo.toml) and the
[toolchain policy](docs/TOOLCHAIN.md).

| Goal | Selection |
| --- | --- |
| Develop the node | Default features include MDBX, admin and MCP support. Each management listener still requires an explicit runtime switch. |
| Match the Linux or macOS native release | `cargo build --locked --release -p neo-node --features full,ai-first,tee` |
| Match Windows x64 | Add `windows-tpm` to the release feature list. |
| Build the companion programs | `cargo build --locked --release -p neo-anvil -p neo-validator` |
| Exercise optional service integrations | Include `enterprise` in the full-feature test lane below. |
| Work on the browser client | Install `wasm32-unknown-unknown` with rustup and run `make build-web`. See [neo-web](neo-web/README.md). |
| Test native packaging | Run `make dist` from a POSIX shell with Make. It stages the three tools in `dist/bin` and writes an archive and checksum into `dist/`. |

The [native packager](scripts/package_native.py) includes specific public
files. Keep local credentials, node data, wallet files, proof inputs, build
directories and private TOML overrides out of commits and release assets.

## Workflow

Use a short-lived branch based on the latest `main`. Common prefixes are
`feature/`, `fix/`, `docs/`, `refactor/` and `test/`. Keep each commit focused
and independently reviewable. When rebasing, resolve conflicts and rerun
the affected checks.

### Commit messages

Use `type(scope): summary` with a short imperative summary. Explain the
behavior, compatibility implications and evidence in the body. Reference
the relevant issue when applicable.

```text
fix(sync): keep the last committed height during snapshot verification
test(consensus): cover restart after a validator leaves the next set
docs(exchange): explain retained receipt history
```

### Code standards

- Follow Rust naming conventions, run rustfmt and document public interfaces.
  Explain invariants and protocol decisions where they matter.
- Use typed errors. Avoid panics on input. Document the safety argument for
  any necessary `unsafe` block and minimize the scope of sensitive data.
- Reuse workspace dependencies. Review new normal, build, optional, target
  and test dependencies against the [layer tests](tests/tests/layer_boundary_tests.rs).
  The four layers cover foundations, protocol and execution, services, and
  node assembly. Each production dependency needs an explicit reviewed edge.
- For optimization claims compare matched inputs, configuration and builds.
  Include the revision, hardware, results and what was checked for equality.

## Testing

Choose the smallest regression that distinguishes the old and intended
behavior. Exercise the success and failure paths, including persisted state,
emitted events and cleanup. Try to demonstrate the failure before applying
a fix. Run the relevant crates and then the workspace gates.

```bash
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets --profile test -- -D warnings
cargo test --locked -p neo-tests --test layer_boundary_tests
cargo test --locked -p neo-execution
cargo test --locked --workspace
cargo test --locked -p neo-node --features full,ai-first,tee,enterprise --bins
cargo doc --locked --workspace --no-deps
```

`make ci` runs the local workspace format, check, Clippy and test targets.
Optional [pre-commit hooks](.pre-commit-config.yaml) can be installed with
`pre-commit install` after installing pre-commit. They check formatting and
lint on commit and run tests and documentation builds on push. These hooks
are local to your clone.

For focused checks, use the [verification scripts](scripts/README.md) and
the matching jobs in [CI](.github/workflows/ci.yml).

```bash
bash scripts/verify-local.sh offline
python3 -B scripts/test_release_workflow.py
node --test scripts/test_admin_refresh.mjs scripts/test_explorer_refresh.mjs
python3 -B scripts/verify_roles.py --help
```

On Windows, `.\scripts\verify-local.ps1 offline` runs the offline lane.
The [private network workflow](.github/workflows/private-network.yml) covers
multi-node scenarios. Consult [devnet](docs/DEVNET.md) before starting
validators. Use isolated directories and test-only identities.

### Protocol changes

Target Neo N3 `v3.11.6` through `HF_Iara` and NeoVM `v3.11.5`. Exercise the
height before activation, the activating height and the following height.
Check validation, execution, fees, persistence, replay and cache behavior
against the same network settings. State roots alone cannot establish
receipt, VM state or notification equality. Record the compared heights and
which fields each reference actually retained.

See [protocol consistency](docs/PROTOCOL_CONSISTENCY.md),
[the differential oracle](tools/parity-oracle/README.md) and
[the snapshot evidence](docs/NCSP_SYNC_ACCEPTANCE.md). Independent projects
under `zkvm/` and `fuzz/` have their own manifests and lockfiles. A workspace
test does not exercise all of them.

## Pull request process

Use the [PR template](.github/pull_request_template.md). Include the reason
for the change, a minimal reproduction, test results and unverified cases.
For UI changes include a redacted screenshot when useful. Explain any data
migration and rollback requirements. Update the relevant guides and add a
short entry under `Unreleased` in [CHANGELOG.md](CHANGELOG.md).

Run the required checks and address review feedback. At least one maintainer
approval is required for a pull request. Maintainers handle the merge.
For packaging, tag and publication steps see the [release guide](docs/RELEASE.md).

## Security

Keep private keys, tokens and credentials out of examples, logs and issue
reports. Validate external inputs and preserve policy checks on every
entry point. `bash scripts/security-check.sh` runs a focused set of local
checks. The dependency policy is checked separately in CI. Follow
[SECURITY.md](SECURITY.md) for confidential reports.

## License

Contributions are licensed under the [MIT License](LICENSE).
