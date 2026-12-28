# SGX Evidence Helper

Generates initial SGX quote evidence for a build of `neo-node` with the
`tee-sgx` Cargo feature.

This helper:
- Creates a random 32-byte sealing key.
- Computes `report_data[0..32] = SHA256("neo-tee-sgx-sealing-key-v1" || sealing_key)`.
- Generates an SGX report inside a real enclave.
- Gets a DCAP quote from the QE.
- Writes:
  - `sgx.quote`
  - `sgx.sealing_key`

The [keystore](../../neo-keystore/src/tee/) reads this startup evidence.
Fresh attestations have a separate [quote service](../../docs/tee-sgx-quote-service.md).

## Prerequisites

- Real SGX hardware and driver (`/dev/sgx_enclave`, `/dev/sgx_provision`).
- SGX SDK installed. Default path used by this helper:
  - `/tmp/intel-sgxsdk/sgxsdk`
- DCAP quote libs installed (`libsgx_dcap_ql.so`).

## Build

Run these commands from the repository root in the same shell.

```bash
cargo build --locked -p neo-node --features tee-sgx
make -C tools/sgx-evidence-helper
```

Optional SDK override:

```bash
make -C tools/sgx-evidence-helper SGX_SDK=/path/to/sgxsdk
```

## Generate Evidence

Use a fresh directory for each exercise. Generating new evidence replaces
the sealing key in the selected directory.

```bash
evidence=$(mktemp -d)
./tools/sgx-evidence-helper/sgx_evidence_helper "$evidence"
```

This writes `sgx.quote` and `sgx.sealing_key` under `$evidence`.

## Run neo-node strict tee-sgx

```bash
./target/debug/neo-node \
  --network testnet \
  --tee \
  --tee-data-path "$evidence" \
  --tee-ordering-policy batched
```

## Notes

- By default this helper creates a non-debug enclave (`SGX_DEBUG=0`).
- If you need debug enclave output for troubleshooting:

```bash
make -C tools/sgx-evidence-helper SGX_DEBUG=1
NEO_SGX_HELPER_DEBUG_ENCLAVE=1 ./tools/sgx-evidence-helper/sgx_evidence_helper "$(mktemp -d)"
```
