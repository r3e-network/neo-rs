# Crate publication

The node's foundation crates are the canonical implementation of the Neo N3
protocol primitives. `neo-rust-sdk` (`neo3` on crates.io) consumes them so the
SDK and the node share one implementation instead of maintaining two; this
document records what publishing them requires.

## Publication names

A crates.io name is publishable only if nobody owns it yet. Checked 2026-11-30:

| Workspace crate | crates.io status | Publication name |
| --- | --- | --- |
| neo-primitives | **taken** (`neo-primitives` 3.4.0, another Neo N3 project) | `neo3-primitives` |
| neo-io | **taken** (`neo-io` 0.1.0, unrelated neuroscience tooling) | `neo3-io` |
| neo-json | free | `neo3-json` |
| neo-crypto | **taken** (`neo-crypto` 0.1.3, unrelated encryption library) | `neo3-crypto` |
| neo-vm | free (`neo-vm-core`/`neo-vm-guest` exist; `neo-vm` does not) | `neo3-vm` |
| neo-protocol | **taken** (`neo-protocol` 3.4.0, another Neo N3 project) | `neo3-protocol` |
| neo-smart-contract | free | `neo3-smart-contract` |
| neo-rpc-client | free | `neo3-rpc-client` |
| neo-wallets | free | `neo3-wallets` |
| neo-fs | free | `neo3-fs` |

Decision: publish the whole family under the uniform **`neo3-*`** prefix. A
mixed scheme (free names kept, taken names renamed) would split the family
across two conventions. The `neo3` prefix matches the published SDK crate, so
the SDK ecosystem reads as one family: `neo3` (SDK) over `neo3-primitives`,
`neo3-crypto`, … (node crates).

Each renamed package keeps its current lib target name
(`[lib] name = "neo_primitives"`), so every `use neo_primitives::…` in the
workspace and in the SDK's facade modules stays untouched; only manifest dep
keys change.

## Publication order

Publish leaves first; `cargo publish` converts internal path dependencies to
crates.io requirements, so a crate can only publish after everything beneath
it exists at the same version:

1. `neo3-primitives` (layer 0, no neo-* deps)
2. `neo3-json` (layer 0)
3. `neo3-io` (needs 1)
4. `neo3-crypto` (needs 1, 3)
5. `neo3-vm` (needs 1, 3, 4)
6. `neo3-protocol` (needs 1-5)
7. `neo3-smart-contract`, `neo3-native-contracts` (need 1-6)
8. `neo3-wallets`, `neo3-rpc-client`, `neo3-fs` (need 1-7)

## Procedure

Run every command through the pinned toolchain environment
(`.target-tee/q-env.ps1`): a stray cargo from PATH parses the workspace
differently and rejects `neo-light-client`'s `default-features` inheritance
that the pinned cargo 1.100.0 accepts.

Validate a manifest without building (fast):

```powershell
. .target-tee/q-env.ps1
cargo package --no-verify --allow-dirty -p neo-primitives
```

Dry-run the full publish (builds, then stops before upload):

```powershell
cargo publish --dry-run --allow-dirty -p neo-primitives
```

Version policy: the workspace version (`0.23.0`) carries until the first
publication; foundation crates then publish at that version and the workspace
pins internal deps with explicit `version = "…"`, so every later bump is one
`[workspace.package]` edit plus a lockfile regen.

## SDK switch procedure

`neo-rust-sdk` currently depends on these crates through git tags
(`neo3-*`/`neo-*` `git = "…/neo-rs", tag = "v0.23.0"`), because crates.io
forbids git dependencies. After the crates exist on crates.io, replace each
git dependency with `version = "0.23.0"` (or the matching family version) and
release the SDK. Keep the git tag and the crates.io version in lockstep: one
node release = one tag = one family version.
