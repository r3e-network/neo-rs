# Inspect indexed NCSP v4 and verify contract state

Use `neo-node ncsp inspect` to check a signed **v4** package offline before
importing it. Separate SP1 programs for single frames and subtrees can
prove that the complete set of plain contract rows in the package rebuilds
an independently authenticated Neo Merkle Patricia trie (MPT) root.

**Receipts and transfers still require separate evidence.** The MPT commits
to state at one height. It does not record which transactions produced that
state, the order of notifications or the contents of a plugin database.
Two packages can have the same contract-state proof and different receipts.
Proof verification alone cannot authorize an import or establish MainNet history.

## What each check establishes

| Operation | Evidence on success | Remaining checks |
| --- | --- | --- |
| `neo-node ncsp verify` | The pinned operator signed the exact file bytes. | Package contents, chain identity and history. |
| `neo-node ncsp inspect` | The signature, v4 structure, record formats, ordering, counts and content digests pass local checks. | Ledger continuity, fork rules, archive links, state root, execution and proof verification. |
| SP1 host `verify` | A proof for the pinned program matches the local contract-state journal and the supplied checkpoint. | Authentication of that checkpoint and independent evidence for history and indexes. |
| SP1 host `shards verify` | Every required subtree proof matches local data and the combined root matches the supplied checkpoint. | Same external trust requirements as a single-frame proof. |
| [Indexed import](fast-sync.md#restore-role-indexes-with-ncsp-v4) | The node checks chain identity, independent RPC commitments, witnesses, retained ledger, rebuilt root and requested indexes. A full-state receiver also checks archive references. | Earlier execution and index completeness still depend on the source and its retention policy. |

By default the importer runs without a proof. A [receiver policy](#require-proof-verification-at-import)
can require the importer to verify SP1 independently. Neither mode replays
the v4 transaction history. A [compact v3 replay tail](ncsp-v3.md#import-checks)
executes only the blocks after its cutoff.

## Inspect a package locally

Use Bash in a private working directory with `neo-node` on `PATH`.
Place `checkpoint.ncsp` and `checkpoint.ncsp.sig` together. Obtain
`operator.pub` from an independently approved [operator key](ncsp-signing.md)
and `snapshot.id` from a trusted record of the intended export. Each file
contains one line of hex, respectively 3,904 and 64 characters. Keep the
operator's signing key on the signing host.

```bash
set -euo pipefail
set -o noclobber
umask 077
export NEO_NCSP_ML_DSA_PUBKEY
NEO_NCSP_ML_DSA_PUBKEY="$(cat ./operator.pub)"
neo-node ncsp inspect --package ./checkpoint.ncsp \
  --expect-id "$(cat ./snapshot.id)" > ./inspect.json
```

`--pubkey HEX` overrides the environment for this command. Use `--sig PATH`
for a different sidecar. If you have no independent ID, omit `--expect-id`
and treat the reported ID as an observation. A mismatch fails before
publishing a requested proof input. Use fresh output paths and check the
exit status before consuming any redirected output.

To check the exact file too, append `--expect-sha256 HEX` with its approved
64 hex digits. The inspector checks this digest after verifying the signature
and before staging any state rows. This works without a receiving profile.
With a receiver, `target.package_pin_checked` reports a matched file pin
from `--expect-sha256` or `[fast_sync] package_sha256`. Both pins must match
the file when supplied together.

The command opens no node database and needs no RPC. Its JSON schema is
`neo-rs.ncsp.inspect.v1`. Check `genesis`, `history.network`, `history.height`,
`history.block_hash` and `history.state_root` against your chain records.
`history.compact_through` includes the last compact height, where original
transaction bodies or witnesses may be unavailable. Receipt counts describe
records present in the file. Inspection does not establish a continuous
receipt range. Without a target it checks framing and records without a
destination hardfork schedule.

In `checks`, `operator_signature` is `ML-DSA-65` and `records_checked` is
`true`. The fields `ledger_checked`, `archive_links_checked`,
`state_root_verified`, `execution_replayed` and `proof_verified` are all
`false`. A non-null `contract_state.journal` is the **expected** public
output of the guest. Running the verifier leaves this report unchanged.

### Compare independently replayed indexes

An exchange can compare receipts and token indexes with a second operator
who replayed the same blocks from an independently checked starting state.
Check network, genesis, height, block hash and root on both sides first.
Agree on the same history window, plugin version, tracking and retention
settings. Two copies of the same upstream snapshot share its omissions.

Read the reference operator's locally recomputed `sections` from its
inspection. Use the SHA-256 for each required nonempty section. Tag 9 is
`application_logs`, tag 10 is `tokens_tracker` and tag 11 is `state_reads`.
Keep these values independent of the candidate package. For example, with
the reference digests in `LOGS_SHA256` and `TOKENS_SHA256` and an approved
candidate file digest in `PACKAGE_SHA256`, run the following check.

```bash
neo-node ncsp inspect --package ./checkpoint.ncsp \
  --expect-sha256 "$PACKAGE_SHA256" \
  --expect-index "application_logs=$LOGS_SHA256" \
  --expect-index "tokens_tracker=$TOKENS_SHA256" > ./compared.json
```

Add `--expect-index "state_reads=$READS_SHA256"` if you also require read
records. Repeat the option once per required name, using 64 hex digits
without a prefix. A duplicate name, missing or empty section, or mismatch
fails before publishing any proof input. On success `checks.indexes_matched`
lists the requested names in tag order. This field is absent by default.
The comparison covers all stored records in those sections, including
metadata. Different retention policies can produce different digests. A
different archive mode or set of state-root witnesses can change the full
`snapshot_id` while the selected indexes still match.

After import, `snapshot_history.source.indexes` records `rows` and `sha256`
for each nonempty source section, even for locally disabled services.
Older installations can lack these fields. Check the local coverage and
live plugin status separately. Back up the original stores before upgrading.
Older readers with strict metadata schemas may reject newer local records.
The v4 package format, section digests and guest programs are unchanged.

### Check a receiving role

Run in the receiver's working directory so legacy plugin discovery agrees
with startup. Use a trusted local profile. The inspector reads only
configuration and signed public data. It does not open the target databases,
unlock an identity, contact peers or start an RPC server. Set `PACKAGE_SHA256`
to the approved file digest, `HEIGHT` to the checkpoint height and `STATE_ROOT`
to the `0x`-prefixed RPC hash at that height from an
[independently verified source](#verify-independently).

```bash
neo-node ncsp inspect --package ./checkpoint.ncsp \
  --role exchange --network mainnet --config ./exchange.toml \
  --trust-ncsp-indexes --expect-sha256 "${PACKAGE_SHA256:?}" \
  --trusted-state-root "$HEIGHT:$STATE_ROOT" > ./receiver.json
```

Use the same explicit role, network and index options intended for restore.
For a private committee, pass its TOML and omit the built-in network name.
`--state-root-full-state` adds the historical trie requirement.
Without explicit target selectors, `NEO_ROLE`, `NEO_CONFIG` and `NEO_NETWORK`
do not select a recipient. The ordinary report omits `target`.

The example also works with [minimum history requirements](fast-sync.md#require-history-at-installation)
in `exchange.toml`. Supply index trust and a file pin via the profile or
the flags shown. Use `--ncsp-package-sha256` in place of `--expect-sha256`
when installing. To check an existing policy, add `--ncsp-policy ./approved.json`
or set `[fast_sync] ncsp_policy`. Inspection checks the package against the
policy without running the proof verifier. `--write-checkpoint-policy` cannot
be used with an existing policy from either source.

An incompatible recipient fails before publication of any requested proof
input. `target.package_compatible=true` covers network magic, genesis,
any configured file or root pin, contract storage format at the selected
fork height and the receiving index requirements. StateReads coverage
comes from the completed intervals in the package. Empty read sets count
within a recorded interval. A missing interval remains unknown.
`history.state_reads.coverage.continuous_from` is the first height of the
last continuous run through the checkpoint. `covered_blocks` counts
heights across all recorded intervals, including genesis when recorded.
`ranges` is the number of disjoint intervals. When StateReads is present,
the last recorded interval must reach the checkpoint.

The inspector and importer share the full-state, retention and tracking
requirements. When configured, `target.require_history` lists the requested
starts. The inspector compares them against the package's ledger and compact
boundaries, log retention and recorded StateReads ranges.
Only installation checks transaction and receipt continuity block by block
in the restored stores. A successful preflight cannot establish live query
coverage or prove historical execution.

An in-memory receiver loses its data on exit.
Review `target.in_memory` before planning a one-shot restore. A standalone
TOML file with no role, no built-in network and only a storage path still
uses memory. Use `--backend mdbx` with a configured storage directory for a
durable restore. Unknown or unavailable engines fail this preflight. Only the
running importer can verify the destination, service availability, tip
witness, ledger and required execution indexes. Election, signer readiness
and external storage are separate checks.

## Verify a small checkpoint with SP1

### Build and pin the program

Use a reviewed source checkout on Linux or WSL. The separate `zkvm/sp1`
workspace requires the SP1 toolchain and a host Rust toolchain. The
following offline build assumes its locked dependencies and tools are
already installed. Set `NEO_RS_SOURCE` to the absolute checkout path.
Continue in the shell and working directory used for inspection.

```bash
(
  cd "$NEO_RS_SOURCE/zkvm/sp1"
  export CARGO_NET_OFFLINE=true
  export CARGO_TARGET_DIR="$PWD/target"
  rustc +succinct --version
  cargo build --locked --release -p neo-zk-ncsp-host
)
host="$NEO_RS_SOURCE/zkvm/sp1/target/release/neo-zk-ncsp-host"
"$host" vkey
```

The host embeds `neo-zk-ncsp-guest`. Its `build.rs` locks the guest build,
strips symbols and remaps the canonical checkout and Cargo home paths to
`/neo-rs` and `/cargo`. This reduces path dependence in symbols and panic
locations. Keep the source revision, `zkvm/sp1/Cargo.lock`, patched SHA-256
dependency, toolchain and build options fixed. Compare the resulting
`vkey` against a separately approved build before accepting proofs.
The block-transition guest in the same workspace uses a different key.

One Linux/WSL reference build used locked SP1 `6.10.0` and
`rustc +succinct 1.96.0-dev`. These values are for reproducing that
experiment only. Establish your own trusted program key.

| Artifact | Observed value |
| --- | --- |
| NCSP guest ELF SHA-256 | `38436eb3533c3004dffd596a5c957b73f3086ee83db0a804dc8efdedc2768f53` |
| SP1 program key | `0x00f34936f60696c1db3463d35e30aa2900c607bb0b46dd59a9b3b61ef65e9ac3` |

### Produce a proof

If `contract_state.journal` is `null`, use the
[subtree path](#verify-larger-checkpoints-by-subtree). A single-frame proof
requires **all** plain contract rows in one bounded input.

```bash
neo-node ncsp inspect --package ./checkpoint.ncsp \
  --expect-id "$(cat ./snapshot.id)" \
  --state-input ./state.ncsi > ./state-inspect.json
"$host" execute --input ./state.ncsi
"$host" prove --input ./state.ncsi --out ./state.sp1proof
```

`execute` runs the guest and compares its journal with the host's native
result. Both `execute` and `vkey` return `verified=false`. `prove` uses a
local CPU, verifies the resulting proof and writes it to a new file.
Its default mode is core. Add `--compressed` for a recursively compressed
proof. Both `--state-input` and `--out` refuse to replace existing files.
Send the proof alongside the package and detached signature. The receiver
can verify them without the `.ncsi` file, which contains the plain state rows.

### Verify independently

On the receiving host, run inspection locally against the approved
operator key and set `host` to your trusted verifier binary. Obtain the
following values independently of the prover and the signed package.

- `EXPECTED_VKEY` is the approved `vkey` including `0x`.
- `NETWORK_MAGIC` is the decimal network magic from your own configuration.
  `GENESIS_HASH` identifies the expected genesis block.
- `HEIGHT` is a positive committed height. For example, use an independently
  verified node on that chain to authenticate `getblockhash(HEIGHT)` and
  `getstateroot(HEIGHT)` with the corresponding [witness checks](fast-sync.md#signature-and-rpc-checks).
  Set `BLOCK_HASH` and `STATE_ROOT` to the two hashes at that height.
  Use Neo RPC hash notation for all three hashes.

```bash
"$host" verify --proof ./state.sp1proof --report ./inspect.json \
  --expected-vkey "$EXPECTED_VKEY" --network "$NETWORK_MAGIC" \
  --genesis "$GENESIS_HASH" --block-hash "$BLOCK_HASH" \
  --trusted-state-root "$HEIGHT:$STATE_ROOT"
```

Require successful exit, `scope="contract_state_only"` and `verified=true`.
Omitting `--report` reads JSON from standard input. The limits are 64 KiB
for the report and 128 MiB for the serialized proof. The verifier checks
the local program key, all five checkpoint fields, the report schema and
exact journal bytes, then verifies the proof. It reads only `schema` and
`contract_state.journal` from the report. It never fetches chain anchors.
Compare `snapshot_id` separately to identify the logical contents of
the signed export. After import, `snapshot_history.source` can identify
the package even when the receiver skipped unconfigured index sections.

## Verify larger checkpoints by subtree

For an indexed package above the one-frame limit, ask the inspector to
stream every contract row to a new file. This can require substantial
temporary disk space. The stream contains uncompressed public state.
`--state-stream` and `--state-input` are mutually exclusive.

Run the following on both machines with independently obtained pins. The
operator and the verifier must agree on `--rows-per-shard`. Keep the stream
and the inspection local to each machine. Only the proof files need to move
from the prover to the verifier. Use a dedicated directory per checkpoint.

```bash
neo-node ncsp inspect --package ./checkpoint.ncsp \
  --expect-id "$(cat ./snapshot.id)" --state-stream ./state.ncsr \
  > ./local-report.json
"$host" shards vkey
input=(--stream ./state.ncsr --report ./local-report.json
       --network "$NETWORK_MAGIC" --genesis "$GENESIS_HASH"
       --block-hash "$BLOCK_HASH" --trusted-state-root "$HEIGHT:$STATE_ROOT"
       --rows-per-shard 8192)
"$host" shards plan "${input[@]}" --details --native
```

The native pass computes the root directly and outputs `root_checked=true`
on a match. It always outputs `verified=false`. For a routine restore it is
usually much cheaper to check the original state directly. Proof generation
can consume tens of GiB of RAM even for a small shard. Keep proving off a
live signing node.

The SP1 program for subtrees has a different key. Use the value from an
independent trusted build for `SHARD_VKEY`. With the Linux toolchain above,
two checkout paths produced ELF SHA-256
`2d028aaa408b57669ab36d26d9eb414ca966841ccb26acc97952fbe40d628802`
and the observed key was
`0x00041726fe910286b83aee2b492e3cdf470a866eae5ef32ca159d7fc5591f093`.
Both are reproduction references only.

```bash
proofs=(--proofs ./parts --expected-vkey "$SHARD_VKEY")
# Prover. Resume by repeating the same command with the same directory.
"$host" shards prove "${input[@]}" "${proofs[@]}"
# Verifier. Use the proofs and the verifier's own local-report.json and state.ncsr.
"$host" shards verify "${input[@]}" "${proofs[@]}"
```

Require successful exit, `verified=true`, `root_checked=true`,
`verified_shards == shards`, `proven_rows == rows` and `native_rows == 0`.
An existing file is checked before reuse. A missing or invalid proof stops
strict verification. A mismatch of the final root also fails the command.

- `shards prove --index N` handles just one zero-based shard. Operators may
  split this work across separate machines. One verified file does not
  authenticate the whole checkpoint. The command reports `verified=false`.
- `shards verify --native-rest` explicitly allows missing shards to be
  evaluated locally if at least one proof is present. Any invalid proof
  still fails. If any row uses native evaluation, `verified` remains false.
  This mode is for measuring partial coverage.

### How the verifier checks coverage

`NCSR` v1 shares the 120-byte header and row encoding of `NCSI` below,
apart from the magic. Its count covers the whole stream. It does not
enlarge the bounded guest input. The planner checks strict ordering, exact
row count, trailing bytes, the local state digest and independent anchors.
It holds one pending frame and a bounded table of at most 131,072 subtree
descriptors. Each frame contains 1 to 8,192 rows and at most 8 MiB including
the header.

Splits occur where actual keys diverge, including at odd nibble depths. A
key terminating at a branch occupies slot 16. Every child has its original
full keys in the input. The guest checks their common prefix, removes the
specified number of high-first nibbles, and rebuilds that subtree from empty.
The verifier reconstructs the upper branches and compressed extensions
using local keys and the proven subroots. The publisher never supplies the
layout used for verification.

An `NCSF` frame starts with the 120-byte header, uses the shard row count,
and adds a little-endian u32 prefix depth at offset 120 before the rows.
Its `NCSW` journal is 188 bytes. The first 124 bytes are the same header
with journal magic, followed by the 32-byte SHA-256 of
`b"neo-rs:NCSP:contract-shard:v1\0" || row_bytes || count_le64` and the
32-byte subtree root in Neo's internal order. The supplied global root in
the header is a checkpoint label. Only full recomposition establishes the
match to that root.

### Reproduce the offline devnet check

With the devnet test dependencies installed, run from the repository root
and choose a new private temporary directory. The integration test writes
the signed public snapshot, public key, local report, input and a checkpoint
from another member. It does not export a wallet or signing key. Use these
test anchors only for the generated network.

```bash
lab="$(mktemp -d)"
NEO_TEST_NCSP_FIXTURE="$lab/fixture" cargo test --locked -p neo-node \
  --features full,ai-first,tee --test devnet_smoke -- --ignored --exact \
  exchange::indexed::signed_archive_snapshot_restores_history_and_proofs \
  --test-threads=1
python3 -I -B zkvm/sp1/tests/ncsp_smoke.py \
  --node ./target/debug/neo-node --host "$host" --fixture "$lab/fixture" \
  --proof "$lab/single.proof" --expected-vkey "$EXPECTED_VKEY" \
  --shard-vkey "$SHARD_VKEY" --shard-proofs "$lab/parts" --prove --negative
```

Omit `--prove` to repeat verification with those proof files. The test
deliberately uses a row limit just below the devnet row count to force a
split even when the whole checkpoint fits a single guest.

## Verify an approved package in one command

For unattended use, `zkvm/sp1/verify_ncsp.py` in the source checkout
(`scripts/verify_ncsp.py` when extracted from the native release archive)
accepts a local signed file, independent operator key, exact file digest,
checkpoint and approved SP1 program key. Use a node with `ncsp inspect
--expect-sha256` support. The wrapper creates a fresh inspection
in a private temporary directory and verifies the supplied SP1 proof or
the full set of subtree proofs. It then removes the temporary data.
Binary installation and automatic upgrade do not install the script or
SP1 host. Extract the script separately or use the matching source tree.
Optional index comparisons check digests. They do not prove transaction
receipts or replay execution. The wrapper never generates proofs, accesses
the network or starts a node service. Use only trusted local executables.

After building the verifier and establishing independent pins as above,
run one of the following commands in Bash. Set `PACKAGE_SHA256` to the
approved 64 hex digits for this exact file, with no `0x` prefix. Set
`NETWORK_MAGIC` to a decimal network magic. Use RPC display order with
`0x` for hashes and program keys. `--expect-id` is optional.

```bash
set -euo pipefail
verify=(python3 -I -B "$NEO_RS_SOURCE/zkvm/sp1/verify_ncsp.py"
  --node "$(command -v neo-node)" --host "$host"
  --package ./checkpoint.ncsp --operator-key ./operator.pub
  --package-sha256 "$PACKAGE_SHA256" --expect-id "$(cat ./snapshot.id)"
  --network "$NETWORK_MAGIC" --genesis "$GENESIS_HASH" --block-hash "$BLOCK_HASH"
  --trusted-state-root "$HEIGHT:$STATE_ROOT")
```

For either proof mode, you can append [independent index
checks](#compare-independently-replayed-indexes) to the `verify` array.

```bash
verify+=(--expect-index "application_logs=$LOGS_SHA256"
         --expect-index "tokens_tracker=$TOKENS_SHA256")
```

On success the optional `matched_indexes` object gives each requested
section's `rows` and `sha256`. These comparisons are separate from the
proof. The proof still covers only contract state. The wrapper does not
establish history completeness or enable index trust.

For a single frame, use the approved single-frame key and full proof.

```bash
"${verify[@]}" --proof ./state.sp1proof --expected-vkey "$EXPECTED_VKEY"
```

For a partitioned state, use the subtree key and every proof in the plan.
Use the same row limit as the prover.

```bash
"${verify[@]}" --proofs ./parts --rows-per-shard 8192 --expected-vkey "$SHARD_VKEY"
```

Check the selected command's exit status and single JSON
result (`schema=neo-rs.ncsp.verify.v1`, `scope=contract_state_only`,
`verified=true`, `proven_rows=rows`). A missing shard, unverified result,
incorrect file or unrelated checkpoint fails without a success report.
The wrapper never permits `--native-rest`. By default `node_args` contains only
`--ncsp-package-sha256` and the matching digest. Pass those values as
separate arguments to the [normal v4 import](fast-sync.md#pin-the-approved-v4-file)
after reviewing the remaining trust conditions. Avoid shell evaluation
of reports. The node still requires explicit index trust, the approved
operator key and independent reference checks. It never infers an approval
from a proof file.

## Require proof verification at import

Use a **local** JSON policy to make a proof mandatory. Only the receiving
operator can choose this file. The archive, catalog and RPCs cannot select
the verifier, proof, program key or root authority. Keep the policy and
trusted executables outside directories writable by the provider.

The following example continues the Bash `verify` array above. Verify the
build and SHA-256 of `host` through your own release process before running
it. The wrapper records that executable's digest. The digest identifies
the executable you chose and does not vouch for its provenance. Generate a
new policy on the receiving host after staging the files at their final
paths. Choose **one** command.

```bash
# Single-frame proof
"${verify[@]}" --proof ./state.sp1proof --expected-vkey "$EXPECTED_VKEY" \
  --write-node-policy ./approved.json
```

```bash
# Every subtree in the plan
"${verify[@]}" --proofs ./parts --rows-per-shard 8192 --expected-vkey "$SHARD_VKEY" \
  --write-node-policy ./approved.json
```

Both commands default to `--root-authority state_validator`. At least one
reference RPC must return a verified StateValidator witness. If an
independently authenticated replay checkpoint has no witness, explicitly
add `--root-authority pinned_checkpoint` and follow the
[two-provider procedure](fast-sync.md#recover-without-a-statevalidator-witness).
Both modes check the independent checkpoint and every supplied tip witness.

A successful wrapper run creates the file without replacing an existing
path. Only `--expect-index` entries supplied by the operator become required
index matches. A proof file alone never enables verification. Review the
policy before starting the import. Supply the printed `node_args` as an
argument vector or pass the same options explicitly. For example, with
the exchange profile and credentials from the [v4 guide](fast-sync.md#destination)
and two approved reference hosts, use the following command.

```bash
export NEO_NCSP_ML_DSA_PUBKEY="$(cat ./operator.pub)"
export NEO_NCSP_STATE_ROOT_RPC="${RPC_A:?},${RPC_B:?}"
export NEO_NCSP_SP1_HOST="$(realpath "$host")"
neo-node --network mainnet --config ./exchange.toml \
  --rpc-user exchange-custody --rpc-pass-file ./secrets/rpc.pass \
  --import-ncsp ./checkpoint.ncsp --import-only --trust-ncsp-indexes \
  --ncsp-package-sha256 "$PACKAGE_SHA256" --trusted-state-root "$HEIGHT:$STATE_ROOT" \
  --ncsp-policy ./approved.json
```

The node independently measures the signed package, derives the journal
or NCSR stream, and runs the pinned verifier **before** replacing ledger
or plugin contents. A missing part, a partial proof or native fallback,
a wrong key, a timeout or an inconsistent verdict aborts the import.
There is no fallback to an unproven import. Actual restoration checks the
file again, recomputes the root and applies all ledger and index checks.
The proof covers contract state only.

### Policy fields and files

| Field | Meaning |
| --- | --- |
| `schema` | `neo-rs.ncsp.policy.v1`. The JSON file is limited to 64 KiB. Unknown and duplicate fields fail. |
| `root_authority` | `state_validator` or `pinned_checkpoint`. The [native policy writer](fast-sync.md#recover-without-a-statevalidator-witness) emits the latter and omits `sp1`. |
| `network`, `genesis`, `height`, `block_hash`, `state_root` | Network magic and exact non-genesis checkpoint. Use canonical lowercase RPC hashes with `0x`. |
| `package_sha256`, `operator_key_sha256` | Exact file and decoded public-key bytes. SHA-256 values are 64 lowercase hex digits without `0x`. |
| `expected_indexes` | Map from `application_logs`, `tokens_tracker` or `state_reads` to a required nonempty section's SHA-256. An empty object requests no independent digest matches. |
| `sp1` | Optional object. When present, require `verifier_sha256` and `expected_vkey` plus either `proof` or both `proofs` and `rows_per_shard`. Omit the object to disable this requirement. Explicit null fails. |

- `--ncsp-policy` or `[fast_sync] ncsp_policy` resolves relative to the node
  working directory. Relative proof paths resolve from the policy's parent.
  The wrapper emits absolute proof paths. Use a dedicated directory
  containing `part-000000.proof` through the final part, with no gaps or
  additional `.proof` files. Each proof must be a nonempty regular file of
  at most 128 MiB. The limits are 131072 parts and 1–8192 rows per subtree.
- Provide an absolute `NEO_NCSP_SP1_HOST` or install `neo-zk-ncsp-host`
  next to `neo-node`. On Windows the executable name ends in `.exe`.
  A compatible host is a separate build. The node stages a private copy
  of up to 512 MiB and checks its digest before running it. Provide an
  executable temporary filesystem and space for the full uncompressed
  NCSR stream when checking shards. Verification has a 180-second base
  deadline plus five seconds per shard, capped at six hours.
- `--check-config` validates the policy and configured pins offline.
  `ncsp inspect --config` also checks package identity and requested
  digests. `target.root_authority` and `target.proof_required` report
  requirements. `checks.proof_verified` remains false on inspection.
  Neither operation executes the verifier.
- After import, check `snapshot_history.source.assurance` in authenticated
  Web or Agent status. It records `root_authority`, `state_validator_witness`,
  `rpc_origins`, `matched_indexes` and optional `proof`. For a proof, compare
  `scope`, `mode`, `vkey`, `verifier_sha256` and `proven_rows` with the
  approval. For shards also check `verified_shards` and `rows_per_shard`.
  The receipt describes this import. A later export does not transfer it.
  Keep the [same policy on restart](SYSTEM_INTEGRATION.md#ncsp-service-policy)
  to continue requiring the original evidence.

## Reproduce the digests

The reference implementation is in `neo-node/src/sync/ncsp/indexed/`,
primarily `format.rs`, `records.rs` and `commitment.rs`. Each digest uses
one SHA-256. The formulas use byte concatenation `||`, fixed-width
little-endian integers `u32` and `u64`, one-byte `tag`, and a single
trailing zero byte written as `\0` in each ASCII domain. Feed raw digest
bytes into subsequent hashes. The report prints lowercase hex.

1. `package_sha256` covers the exact `.ncsp` file. `operator_key_sha256`
   covers the 1,952 decoded public-key bytes. The detached signature is
   separate from the package.
2. Decode each section to its strictly increasing byte-key order. Retain
   the stored value bytes, including any plugin-specific codec. Include
   every section in order, even an absent section with count zero. Each
   item in `sections` reports `tag`, `rows` and `sha256`.
3. Encode the signed manifest as `serde_json::to_vec(&manifest)` on the
   decoded v4 `Manifest` struct in declaration order (`genesis` then
   `history`). Use the original manifest before adding observed receipt
   counts or local import metadata. Re-serializing the inspection report
   or sorting JSON properties gives a different input.

| Tag | Section |
| --- | --- |
| 8 | Chain, including ledger and StateService records |
| 9 | ApplicationLogs |
| 10 | TokensTracker |
| 11 | StateReads |

```text
row(k,v) = u32(len(k)) || u32(len(v)) || k || v
rows[t] = concatenation of all row(k,v) in section t
section[t] = SHA256("neo-rs:NCSP:section:v4\0" || tag(t) || rows[t] || u64(count[t]))
entry[t] = tag(t) || u64(count[t]) || section[t]
snapshot_id = SHA256("neo-rs:NCSP:contents:v4\0" || u32(len(manifest)) || manifest
                     || entry[8] || entry[9] || entry[10] || entry[11])
contract_state.sha256 = SHA256("neo-rs:NCSP:contract-state:v1\0" || state_rows || u64(n))
```

`state_rows` preserves section 8 order and uses the same row encoding.
Exclude keys whose first four bytes decode as signed little-endian contract
ID `-4` (Ledger) or `i32::MIN` (StateService metadata). `n` counts the
remaining rows. This linear digest differs from the MPT root. Recompression
and frame boundaries can change `package_sha256` while leaving `snapshot_id`
stable. Changing a receipt can change `snapshot_id` without changing
`contract_state.sha256` or its journal.

## Input and public journal

`NCSI` v1 contains a 120-byte header followed by `state_rows`. `NCSJ` v1
uses the same header with different magic and appends the 32-byte
`contract_state.sha256` digest, for 152 bytes total. Within the header,
`UInt256` values use Neo's internal `to_array()` byte order.

| Offset | Size | Field |
| --- | ---: | --- |
| 0 | 4 | ASCII `NCSI` or `NCSJ` |
| 4 | 4 | Version 1 followed by three zero bytes |
| 8 | 4 | Network magic |
| 12 | 32 | Genesis hash |
| 44 | 4 | Height |
| 48 | 32 | Block hash |
| 80 | 32 | State root |
| 112 | 8 | Plain contract row count |

The guest accepts 1 through 8,192 rows and at most 8 MiB including the
header and all length fields. Raw MPT keys are 4 through 81 bytes including
the contract ID. Values are 0 through 131,076 bytes. These are trie limits.
For example, the native TemporaryStorage expiration index wraps a contract
key and can reach 81 bytes. Normal contract storage and activation rules
remain subject to the node's protocol checks.

The guest rejects duplicate or descending keys, excluded IDs, invalid
lengths, truncation and trailing data. It inserts each path high nibble
first into an initially empty trie and requires the computed root to
match the header before committing the journal. The journal binds the
checkpoint and the contract rows. It contains neither `snapshot_id` nor
the operator key.

## What a historical proof would require

To establish an execution range, a future verifier would need to start
from genesis or an independently authenticated parent checkpoint and
verify consecutive segments through the claimed end height. Each segment
would have to bind the network, fork schedule, parent hash and initial
state root, verify the full ordered blocks and witnesses, run the native
`OnPersist` and `PostPersist` phases and all transactions, and commit the
resulting roots, receipt data, notifications and applicable index rules.

Every segment's initial checkpoint must match the preceding segment's
final checkpoint. Test heights immediately before, at and after each
activation, including header version changes, Huyao ledger VM-state
recording and TemporaryStorage. Detect missing or duplicated blocks and
compare the derived receipt and transfer commitments with the claimed
range under the same retention settings. A compact interval missing
original witnesses needs those bytes from another source. Today's
contract-state guest provides no such replay or history proof.
