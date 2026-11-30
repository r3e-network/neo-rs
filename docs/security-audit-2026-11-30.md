# Full-Node Security Audit — 2026-11-30

Audited commit: `d9310280e` (`main`), with the fixes of this audit applied on
top of it. Scope: the Neo N3 full node (`neo-node` and its dependency closure,
33 workspace members), target C# Neo N3 v3.11.2 / NeoVM v3.11.3. **Neo N3
only**: no legacy Neo (2.x) format, address version or protocol is read or
kept compatible.

Reference points: C# `neo` v3.11.2 (the protocol reference), neo-go (the
second N3 implementation, where its behaviour is the safer one), and the
RustSec advisory database at the audit date.

## How to read this document

Every finding names the code that proves it and the test that pins the fix.
Findings are grouped by severity. The last section lists what was reviewed
and deliberately left as it is; nothing there is presented as fixed.

## Summary

| Area | Result |
|---|---|
| Consensus path (block verification, import trust, recovery messages) | 1 high finding, fixed |
| Smart contract engine (storage contexts, account creation, `Storage.Find`) | 1 high and 2 medium findings, fixed |
| Wallet and key handling (NEP-2, NEP-6, HSM signature decoding) | 1 critical interoperability defect, 1 medium; fixed |
| Network-facing input (P2P, RPC, admin, signer, validator, health, UPnP) | 5 findings, fixed; 1 documented |
| Configuration and storage paths | 3 findings, fixed; 2 documented |
| Dependencies (`cargo audit`) | every vulnerable advisory in the default graph cleared; the last one (cryptoki, opt-in) upgraded — zero vulnerabilities at the close |
| Local gates | format, clippy, tests, parity, dependency policy, stable check: all six pass after the last change (*Verification*) |

The most serious defects were not in the consensus code but around it: a
contract could forge a storage context to any contract's storage, an offline
block import persisted unverified blocks, and the NEP-2 keys this node wrote
could not be read by any other N3 wallet.

## Findings

### 1. High — a contract could forge a storage context (fixed)

`StorageContext::to_stack_item` put the context on the evaluation stack as a
byte string (contract id, read-only flag), and `from_stack_item` accepted a
context from any byte string, buffer, array or struct. A script could
therefore assemble a context naming the storage of any contract by id and
clear the read-only flag of a context it was handed, where C# passes a
`StorageContext` as an interop object that only the engine creates.

Fix (`neo-smart-contract/src/application_engine/storage_context.rs`): the
context travels as a `StackItem::InteropInterface` (`StorageContextObject`);
popping one succeeds only for an object the engine issued.

Tests: `a_context_assembled_by_the_script_is_refused`,
`a_context_the_engine_issued_still_writes`
(`application_engine/storage/tests.rs`).

### 2. High — offline imports persisted blocks without verifying them (fixed)

`--import-acc` and the NeoFS archive sync handed every block of the package to
the persistence layer as given. The package is a file (or an object on public
storage nodes), so a replaced archive put arbitrary blocks, headers and
transactions into the chain store.

Fix: `NeoSystem::verify_imported_block`
(`neo-system/src/neo_system/persistence/block_flow.rs`) applies the
acceptance check of a peer-sent block: body integrity, then the header against
its predecessor including the validator signature. It runs before the
persistence unit opens, so a refused block leaves nothing behind, not even a
unit; in a write-back run each block is checked against the verified header
of the one before it (`neo-node/src/import_acc/logs.rs`,
`neo-node/src/neofs_sync.rs`).

Test: `a_block_without_a_validator_signature_is_rejected_before_persistence`
(`neo-node/src/import_acc/tests.rs`).

### 3. Critical (interoperability) — NEP-2 keys were not NEP-2 (fixed, breaking)

`KeyPair::to_nep2` / `from_nep2` wrote the 39-byte payload as Base64, with a
flag byte that is not the NEP-2 one and an address hash that is not derived
as NEP-2 says. No other N3 wallet could open a key this node exported, and a
key exported by another wallet did not decrypt here. The NEP-6 `scrypt`
object of a wallet file was ignored: every key was handled with the default
parameters.

Fix (`neo-wallets/src/nep2.rs`, `key_pair.rs`, `account.rs`, `nep6.rs`): the
N3 standard format, `0x0142E0` + 4-byte address hash + 32 encrypted bytes as
a 58-character Base58Check string (`6P...`); scrypt N=16384, r=8, p=8; AES-256
ECB per 16-byte block; the address hash is SHA-256 twice over the address and
is compared in constant time. The wallet's `scrypt` parameters are used for
every key of the file (bounded to `128 * N * r <= 1 GiB`).

Tests: `nep2_opens_a_reference_key_written_by_another_wallet` (the NEP-2
reference vector: passphrase `qwerty`, key `6PYMKWG2sqf...`, address
`NbrUYaZgyhSkNoRo9ugRyEMdUZxrhkNaWB`),
`nep2_string_is_base58check_and_hashes_the_account_address`,
`scrypt_parameters_are_bounded`, `the_wallet_file_scrypt_parameters_are_used`.

**Breaking**: a wallet file written by an earlier neo-rs release keeps its old
`key` strings, which are not NEP-2 and no longer decrypt. Import the account
again from its WIF or private key; address, contract and labels are not
affected. A key exported by an earlier release is in the same non-standard
form: re-export it after upgrading, as no other wallet can read it.

### 4. Medium — multisig account creation did not validate or order keys (fixed)

`System.Contract.CreateMultisigAccount` measured each public key (33 bytes)
but did not decode it, and wrote the keys into the redeem script in the order
given. A key that is not on the curve reached the script, and the account
hash depended on the order of the keys; C# `Contract.CreateMultiSigRedeemScript`
sorts them.

Fix (`application_engine/witness_and_misc.rs`): the keys are decoded (an
invalid point faults), sorted by `Contract::try_create_multi_sig_redeem_script`,
and `System.Contract.CreateStandardAccount` refuses a key that is not on the
curve. `ContractHelper::try_multi_sig_redeem_script` (`helper.rs`) delegates
to the same function, so there is one implementation of the ordering.

Tests: `multisig_accounts_sort_their_keys`,
`multisig_accounts_refuse_keys_that_are_not_points`,
`multi_sig_redeem_script_orders_the_keys`.

### 5. Medium — `System.Storage.Find` truncated its options (fixed)

The options were taken from the bottom 8 bits of the stack Integer, so `256`
read as `FindOptions::None` and `257` as `KeysOnly`. C# faults.

Fix (`application_engine/storage/find.rs`): `u8::try_from` before
`from_bits`; anything outside one byte faults.

Test: `find_options_that_do_not_fit_one_byte_fault`.

### 6. Medium — UPnP replies were read without a bound (fixed)

The device description and the SOAP answer (`neo-p2p/src/upnp.rs`) were read
into memory whole before the XML parser ran, by whoever answered the SSDP
discovery on the LAN.

Fix: a reply is cut at 64 KiB and refused above it (`read_body`), the fault
text of a SOAP error is cut to 256 characters, a description is used only when
it parsed cleanly up to a gateway WAN service, and an absolute `controlURL`
is joined onto the location's scheme, host and port.

Tests: `replies_over_the_size_cap_or_not_text_are_refused`,
`control_url_comes_from_a_gateway_wan_service_only`,
`malformed_descriptions_are_refused_without_hanging`,
`control_urls_are_joined_onto_the_location`.

### 7. Medium — every HTTP listener accepted HTTP/2 and had no request-head deadline (fixed)

The RPC server, the signer server, the validator gateways, the admin console
and the health/metrics listener were served by hyper 0.14 / warp 0.3 with the
`full` feature set: HTTP/2 compiled in, a connection that sent nothing kept
its task and socket, and an address in use panicked on a detached task.

Fix: hyper 1 and warp 0.4. Every listener builds its connections with hyper's
HTTP/1 builder, so HTTP/2 is not served (hyper's HTTP/2 code is still linked
into the node through `reqwest`, the HTTP client of the oracle, probe and AI
modules). Each listener owns an accept loop with a request-head deadline
(15 s admin and health, 30 s signer and validator, the RPC server's configured
header timeout), a connection cap (RPC `MaxConcurrentConnections`, 64
elsewhere, taken after the accept so one over the cap is closed without being
read), a pause after a failed accept, a
bind error as an error and a graceful shutdown. The admin console reads the
client address from the TCP peer of the connection
(`neo-admin/src/api.rs::serve_http1`), which is where `require_auth` takes it
from. The RPC WebSocket upgrade is handed from the gate to the socket.

Tests: `a_stalled_request_head_is_closed_at_the_deadline`,
`connections_over_the_cap_are_closed_without_being_read`,
`an_http2_connection_is_refused`, `the_routes_see_the_peer_of_the_connection_they_arrive_on`
(`neo-admin`); the three first also in `neo-node/src/health.rs` and in
`neo-validator/src/gateway/tests.rs`;
`stalled_request_head_is_cut_off_at_the_deadline`,
`websocket_upgrade_hands_the_connection_to_the_ws_handler`
(`neo-rpc-server/src/routes/gate_tests.rs`);
`declared_body_over_the_limit_is_refused_before_it_is_read`
(`neo-validator`); `an_http2_connection_is_refused`
(`neo-signer-server/tests/e2e_mtls.rs`, the HTTP/2 preface over TLS with a
client certificate).

### 8. Medium — CORS was on by default (fixed)

`neo-node/config/RpcServer/RpcServer.json` shipped `EnableCors: true` and the
node's fallback for `[rpc] cors_enabled` was `true`, so an RPC endpoint
answered requests from any web page the operator visited. Both are `false`.

### 9. Low/medium — peer-controlled inputs that reached a panic or the log unbounded (fixed)

* The service mask of a `Version` message was `1u64 << capability_type`; a
  capability byte of 64 or more panicked on the first message of a connection
  (`neo-p2p/src/p2p/remote_node.rs::service_mask`; test
  `service_mask_ignores_capability_types_outside_the_mask`).
* A `reject` message wrote its whole body into a log line; it is bounded like
  an `alert` body and an oversized one is dropped
  (`remote_node/alerts.rs::reject_reason`; test `reject_reason_is_bounded`).
* The signer server computed a challenge age as `(now - issued_at).abs()` on a
  wire value, which overflows on `i64::MIN`
  (`neo-signer-server/src/protocol/service.rs`; test
  `attest_refuses_a_challenge_at_the_edge_of_the_time_range`).
* PKCS#11 and Ledger signers return ASN.1 DER; the conversion to the 64-byte
  form was lenient. `neo_hsm::der::signature_to_raw` is strict: the length
  must cover exactly the rest, each component 1 to 32 bytes (plus a sign
  byte), no trailing bytes (`neo-hsm/src/der.rs`, 3 tests).

### 10. Low — configuration and storage-path handling (fixed, 2 documented)

* `p2p.max_connections = 0` means "no limit" in the local node and "nothing"
  in the connection path; both limits are refused at `0` now, and so is a
  `min_desired_connections` above `max_connections` (test
  `p2p_limits_are_validated`).
* The RPC bind warning covered `0.0.0.0` only; it covers `::` and `[::]`.
* `check_storage_access` created the directory and wrote a probe file into it
  for a read-only store; it no longer writes, and a read-only store whose path
  does not exist is an error (test
  `a_read_only_store_is_neither_created_nor_written`). A Unix branch that
  compared the directory's own inode blocks with the free-space limit, and so
  always warned, is removed.
* Documented, not fixed: `[state_service] path` is accepted but ignored (state
  roots are stored with the node's chain store). The wallet password
  (`UnlockWalletSection.password`, `--wallet-password`) is a plain `String`
  and is not zeroized.

### 11. Low — the `mempool` message was answered with an empty list (fixed)

`NeoSystem::mempool_transaction_hashes` read a transaction cache that nothing
fills in production. It returns the verified hashes of the pool followed by
the unverified ones, as C# `MemPool.GetVerifiedAndUnverifiedHashes()`
(`neo-system/src/neo_system/context.rs`,
`neo-mempool/src/memory_pool/views.rs`; test
`mempool_inventory_lists_the_pools_verified_and_unverified_hashes`).

### 12. Dependencies

`cargo audit` at the start of the audit reported: `zip` (2.2), `rustls` 0.21
/ `webpki-roots`, `h2`, `url` 2.5.4, `quick-xml` 0.26 (two advisories, CVSS
7.5) and `pprof` 0.13 (unsound). All are cleared: `zip` 9, `rustls` 0.23 with
`tokio-rustls` 0.26 (`ring` provider), `url` 2.5.9, `quick-xml` 0.42. `h2` is
at 0.4.20, the patched release; it stays in the graph as a dependency of
`reqwest` and serves nothing. `pprof` is removed (no code called it, and it
alone pulled the old `quick-xml` into the lock file).

The last vulnerable advisory is closed: `cryptoki` 0.6.2 → 0.10.1 (with
`cryptoki-sys` 0.4), the `0.6` to `0.10` API migration RUSTSEC-2026-0286
(out-of-bounds read when decoding `CKA_ALLOWED_MECHANISMS`) asked for, behind
the opt-in `hsm-pkcs11` feature; the node and the HSM crate compile with it.
`cargo audit` reports zero vulnerabilities. Eight "unmaintained" notices
remain (bincode, chrono, fxhash, humantime, mach, paste, rustls-pemfile,
unsafe-libyaml), none with a fixed release to upgrade to; the four that
`cargo deny check advisories` errors on (humantime, rustls-pemfile,
unsafe-libyaml, chrono — the last only in the windows dependency closure) and
bincode (a warning there) are the only ignores `deny.toml` carries — stale
ignores that no longer matched anything were removed, so a downgrade or a
reintroduction fails the gate — and the advisories check is a hard CI gate
since the change (verified against both the windows and the
x86_64-unknown-linux-gnu closures, warning-free).

## Reviewed and left as it is

* `RecoveryMessage` wire layout (`neo-consensus/src/messages/recovery.rs`):
  identical to neo-go `pkg/consensus/recovery_message.go` (varuint-prefixed
  preparation hash, embedded or referenced `PrepareRequest`). The C# node
  writes a fixed 32-byte hash where neo-go and this node write a varuint of 0
  or 32; the neo-go form is kept, as both implementations agree.
* The `RecoveryMessage` arrays are capped at 255 entries where C# reads up to
  256, and an embedded prepare request is not checked for empty compact
  invocation scripts (neo-go checks that; here a missing or empty script
  fails the signature check that follows). No path was found where the
  difference lets an invalid message through.
* `System.Storage.Find` collects the matching entries when the syscall runs
  (`find_storage_entries`), where C# enumerates lazily. The cost is bounded by
  the contract's storage and charged through gas, but a call over a large
  prefix allocates for the whole result at once. A streaming iterator is a
  change to the read-write set tracker and was not made in this audit.
* `LedgerContext::transactions_by_hash` is a cache that no production path
  fills; it is dead weight, not a defect.
* `profiling-full` enables `tracing-timing` and `tracing-flame`; no code wires
  either into a subscriber, so today the feature adds nothing over
  `profiling`.
* An unknown network magic falls back on the mainnet base protocol settings.

## Verification

Local lanes run on the working tree after the last change
(`scripts/verify-local.ps1 <lane>`):

| Lane | Result |
|---|---|
| fmt | clean |
| clippy | pass |
| test | pass (5751 passed, 0 failed, 80 ignored; 113 s) |
| parity | pass (207 s) |
| deny | pass (licenses, bans, sources; the hard advisories gate on the windows and the linux closures, warning-free) |
| stable | pass (`cargo check --locked --workspace --all-targets` on the stable toolchain) |

Not run in this audit: `miri`, `coverage`, `fuzz`, `formal`,
`release`. `cargo audit` could not refresh the advisory database (the fetch
failed at the network layer) and ran against the local copy; new advisories
published after that copy are not covered.
