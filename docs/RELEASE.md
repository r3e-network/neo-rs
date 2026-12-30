# Release Guide

Use this checklist with the [release workflow](../.github/workflows/release.yml)
and the [toolchain policy](TOOLCHAIN.md). The workflow publishes native
programs, a browser light client and a container image. It does not publish
individual Rust crates.

## Pre-flight
- Align `[workspace.package]` and internal path dependency versions in
  `Cargo.toml`, the version in `neo-web/package.json` and internal dependency
  requirements in `fuzz/Cargo.toml`. The fuzz harness has its own package version.
  Check the root, `fuzz`, `zkvm/neo-zk-guest` and `zkvm/sp1` lockfiles for
  affected path dependencies. Add a dated entry to [the changelog](../CHANGELOG.md).
- Add reviewed operator notes in `docs/releases/vX.Y.Z.md`. Use absolute
  links pinned to the tag so they work on the GitHub release page. Only
  the matching file is used when a new draft is created. An older tag
  without notes falls back to GitHub's generated summary.
- Update compatibility statements in `README.md`, `ARCHITECTURE.md`, `docs/SECURITY.md`, `docs/DEPLOYMENT.md`, and `CHANGELOG.md` for the target Neo N3 and NeoVM releases (`v3.11.6` / `HF_Iara` with NeoVM `v3.11.5`).
- Run the project checks from the repository root. Prepare the reference
  implementations for the [parity suite](../tools/parity-oracle/README.md)
  before running the comparison.
  - `cargo fmt --all --check`
  - `CARGO_BUILD_WARNINGS=deny cargo clippy --workspace --all-targets --profile test`
  - `CARGO_BUILD_WARNINGS=deny cargo clippy -p neo-node --all-targets --features full,ai-first,tee,enterprise --profile test`
  - `cargo test --workspace` and `cargo test --workspace --doc`
  - `cargo test -p neo-node --features full,ai-first,tee,enterprise --bins`
  - `cargo deny check licenses bans sources advisories`
  - `python scripts/verify-native-parity.py`, `python scripts/verify-syscall-parity.py`, `python scripts/verify-opcode-parity.py`, `python scripts/verify-p2p-parity.py`, `python scripts/verify-protocol-presets.py`
  - `python tools/parity-oracle/run_parity_suite.py --suite all --release`
  - `python -B scripts/test_release_workflow.py` exercises packaging and release planning with fixtures.
- Check the [native file list](../scripts/package_native.py), the
  [native README](../README.native.md) and the [browser README](../neo-web/README.md).
  Resolve their local links from each extracted archive. Run
  `node scripts/test_web_bundle.mjs PATH_TO_EXTRACTED_WEB_DIRECTORY`.
- For a local native archive use `make dist` on the intended host. The build
  and staging step both honor `CARGO_TARGET_DIR` and select the host triple.
  The release page contains seven archives, seven SHA-256 sidecars, two
  installers and the unified checksums with their own sidecar.

## Tagging

The `v1.3.0` source tag remains in place. A progress reporting error during
the live backup drill halted the release before any assets were published.
Do not move that tag, re-run its push workflow or backfill its assets.
Use `v1.3.1` for the corrected release.

Use a `v`-prefixed SemVer tag, at most 64 ASCII characters, matching the
`neo-node` package in the tagged commit. For an approved release such as
`v1.3.2`, tag the reviewed commit and push only that tag to the intended remote.

```bash
git tag -a v1.3.2 -m "neo-rs v1.3.2"
git push origin refs/tags/v1.3.2
```

The tag workflow checks the version before building. It packages Linux and
macOS for x86-64 and ARM64, Windows for x86-64, and both `.tar.gz` and
`.zip` for the browser client. Each native archive contains `neo-node`,
`neo-anvil`, `neo-validator`, the example profile, operator guides and
selected scripts. The two macOS jobs use native Intel and ARM64 runners
and test all three tools before packaging. Inspect the actual file list
for older tags.

## Publication and backfills

- For a new release the workflow uploads assets to a draft before publishing
  it. Re-run the original workflow to resume its own draft. An unrelated
  draft requires a maintainer's review.
- A tag push leaves already published release assets in place. A manual
  dispatch with `release_tag` can **replace** published assets for that
  tag. Verify the target commit first. Select `skip_docker` for an
  archive-only backfill. A branch dispatch with no tag builds development
  artifacts without creating a GitHub release.
- Starting with v1.3.1, publication jobs are serialized. Wait for publication
  before pushing another release. GitHub keeps one pending job per group and
  can replace an earlier waiting job with a newer one.
- Only a stable tag push with a version higher than every published stable
  release requests promotion to GitHub's latest release. Build metadata does
  not affect precedence. Prereleases and manual backfills do not promote
  either channel. For eligible historical tags, use a manual backfill from
  the current branch. This excludes the cancelled v1.3.0 release. Re-running
  an original push would use its older workflow rules.
- After publication the workflow builds and pushes a versioned image. A
  separate step checks GitHub's current release again before assigning the
  built digest to `latest`. Check the image separately after publication.

## Post-release
- Check that the published release body matches the reviewed notes for this tag.
- Verify `install.sh` and `install.ps1` separately. The unified
  `SHA256SUMS.txt` covers the seven archives. Check the individual
  `.sha256` files and `SHA256SUMS.txt.sha256` as well.
- Confirm the intended image tag, digest, provenance and SBOM before
  rollout. Monitor height, peers, RPC health and metrics. Keep the previous
  executable and its [rollback instructions](UPGRADE_GUIDE.md) available.
