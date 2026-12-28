# SGX strict-mode per-request quote service

## Overview

Strict SGX mode (`--features tee-sgx`, non-simulation) can only return
attestation reports whose report data is bound to a DCAP-verified quote.
Fresh quotes cannot be minted in-process: `EREPORT` is an enclave-only
instruction and this crate ships no enclave binary. Per-request attestation
(`attest_key`, `attest_ordering`, `generate_report`) therefore delegates quote
generation to an operator-managed sidecar through a small file handshake, then
fully re-verifies every returned quote before use.

Every error path fails closed. A missing, stale, unparsable, mismatched or
unverifiable quote is an attestation failure — never a downgrade to simulated
reports.

## Protocol

| Step | Actor | Action |
|------|-------|--------|
| 1 | node | Writes the exact 64-byte report data it needs attested to `<sealed-data>/sgx.quote_request` (owner-only permissions). |
| 2 | sidecar | Detects the request, generates a DCAP ECDSA quote whose `sgx_report_body_t.report_data` equals the 64 request bytes, and **atomically replaces** the quote file (`<sealed-data>/sgx.quote`, or `NEO_TEE_SGX_QUOTE_PATH`). |
| 3 | node | Polls the quote file until a byte-fresh quote parses with matching report data (bounded by the configured timeout). |
| 4 | node | DCAP-verifies the quote (`sgx_qv_verify_quote` via `libsgx_dcap_quoteverify`), applies collateral/QV policy, and binds the quote identity to the enclave proven at initialization: same MRENCLAVE, same MRSIGNER, same ISV product ID, ISV SVN not lower. |

Initialization remains as before: the init-time quote must bind the sealing
key (`report_data[0..32] == SHA256("neo-tee-sgx-sealing-key-v1" || sealing_key)`)
and requires `NEO_TEE_ALLOW_HOST_SEALING_KEY=1` for host-held sealing keys.

## Configuration

| Env var | Default | Meaning |
|---------|---------|---------|
| `NEO_TEE_SGX_QUOTE_SERVICE` | off | `1`/`true`/`yes`/`on` enables the handshake. Strict opt-in: without it, per-request attestation returns an actionable error instead of waiting. |
| `NEO_TEE_SGX_QUOTE_TIMEOUT_MS` | `2000` | How long the node waits for a fresh quote before failing closed. |
| `NEO_TEE_SGX_QUOTE_POLL_MS` | `50` | Quote file poll interval while waiting. |
| `NEO_TEE_SGX_QUOTE_PATH` | `<sealed-data>/sgx.quote` | Where fresh quotes are expected (mirrors the init-time evidence source). |
| `NEO_TEE_SGX_EXPECTED_MRENCLAVE` | unset | 64 hex chars. Startup and every quote-service quote must carry exactly this enclave measurement. |
| `NEO_TEE_SGX_EXPECTED_MRSIGNER` | unset | 64 hex chars. The quote must be signed by this enclave signer. |
| `NEO_TEE_SGX_MIN_ISV_SVN` | `1` | Minimum enclave security version the quote may report. |

The three identity pins fail closed: an invalid value, or a pin set while the
enclave is simulated, refuses initialization. Unset, strict mode accepts any
enclave whose DCAP-verified quote binds the sealing key.

Verified per-request quotes are cached per report data (max 8 entries, 60 s
TTL) so repeated identical requests (e.g. the fixed privacy-submission
literal) do not hit the sidecar every time. A sidecar that rewrites the same
quote cannot make the node accept stale evidence: the poll loop only accepts
byte-different quotes.

## Sidecar

`scripts/sgx-quote-service.sh <sealed-data-dir> <generator-command...>` drives
the protocol. The generator command receives the 64 report-data bytes as a
hex string in `$1` and must write the raw quote bytes to stdout. Any
enclave-based DCAP quote generator can be wrapped this way; the node does not
trust the sidecar — it re-verifies signatures, collateral and enclave identity
for every quote.

## Security caveats

- Quote verification is real (Intel DCAP QV library); quote *generation* is
  the operator's responsibility. A compromised sidecar can only produce
  quotes for the same enclave identity, or fail — it cannot forge identity.
- Report data is bound exactly to each request; initialization evidence is
  never reused as proof for a different request (R16).
- The hardware path is Linux-only (`/dev/sgx_enclave`, `/dev/sgx_provision`,
  DCAP `.so` libraries). Non-SGX machines fail closed at initialization.
- This remains host-process sealing, not hardware-enforced execution (see the
  crate-level "SGX hardware support status" section).

## Test coverage

- `sgx_quote_service` unit tests: request roundtrip, timeout when no quote,
  matching-quote acceptance, wrong-report-data rejection, stale-quote
  rejection (run with `cargo test --locked -p neo-keystore --features tee-sgx --lib sgx_quote_service`).
- Fail-closed behavior without the service is asserted by
  `attestation/service/tests.rs` (strict mode never emits simulated reports).
- DCAP verification itself requires SGX hardware and the QV library; without
  them every quote is rejected (`HardwareUnavailable`), which is the tested
  Windows/default-build behavior.
