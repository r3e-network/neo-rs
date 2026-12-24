# Release Guide

Steps to cut a production release for `neo-rs` (Rust Neo N3 node).

## Pre-flight
- Bump versions in `Cargo.toml` (`[workspace.package]` and internal crate versions in `[workspace.dependencies]`), `neo-web/package.json`, `fuzz/Cargo.toml`, and update `CHANGELOG.md` with a dated entry.
- Update compatibility statements in `README.md`, `ARCHITECTURE.md`, `docs/SECURITY.md`, `docs/DEPLOYMENT.md`, and `CHANGELOG.md` for the target Neo N3 and NeoVM releases (`v3.11.6` / `HF_Iara` with NeoVM `v3.11.5`).
- Run full verification gates:
  - `cargo fmt --all --check`
  - `CARGO_BUILD_WARNINGS=deny cargo clippy --workspace --all-targets --profile test`
  - `CARGO_BUILD_WARNINGS=deny cargo clippy -p neo-node --all-targets --features full,ai-first,tee,enterprise --profile test`
  - `cargo test --workspace` and `cargo test --workspace --doc`
  - `cargo test -p neo-node --features full,ai-first,tee,enterprise --bins`
  - `cargo deny check licenses bans sources advisories`
  - `python scripts/verify-native-parity.py`, `verify-syscall-parity.py`, `verify-opcode-parity.py`, `verify-p2p-parity.py`, `verify-protocol-presets.py`
  - `python tools/parity-oracle/run_parity_suite.py --suite all --release`

## Tagging
- Tag the commit: `git tag -a vX.Y.Z -m "neo-rs vX.Y.Z"` and push: `git push --follow-tags`.
- `.github/workflows/release.yml` triggers on tags (`v*`) to publish:
  - Multi-platform release archives (`x86_64/aarch64` Linux, `x86_64/aarch64` macOS, `x86_64` Windows) with `neo-node`, `neo-anvil`, `neo-validator`, and `config/config.example.toml`
  - Browser WASM light-client bundle (`neo-rs-vX.Y.Z-wasm32-web-light-client.{tar.gz,zip}`)
  - `install.sh`, `install.ps1`, per-archive `.sha256` files, and unified `SHA256SUMS.txt`
  - Attested Docker image `ghcr.io/<owner>/neo-rs:vX.Y.Z` and `:latest` (with SLSA provenance & SBOM)

## Post-release
- Publish formatted release notes summarizing `CHANGELOG.md` and differential parity evidence.
- Verify `install.sh` / `install.ps1` and checksums against the published release assets.
- Monitor rollout (height parity, peers, RPC health, `/metrics`) and be ready to roll back to the previous tag if needed.
