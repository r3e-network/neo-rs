# `zkNeo` (`neo-rs` zkVM Workspace)

Standalone `#![no_std]` stateless Neo N3 MPT witness + pure-computation NeoVM verifier and **SP1 `v6.10.0`** zkVM prover/verifier (accelerated with Succinct's official SHA-256 AIR precompile patch `patch-sha2-0.10.9-sp1-6.10.0`). Kept outside the root Cargo workspace so default `x86_64` node builds do not pull bare-metal RV32IM linker flags or Linux-only prover crates.

## Layout

- `neo-zk-guest/` — Target-agnostic `#![no_std]` + `alloc` verifier library (`#![deny(unsafe_code)]`):
  - `src/mpt.rs`: canonical Neo N3 `NBSW` witness decoder, content-addressed `SHA256(SHA256(body))` store, deterministic `put_node`/`delete_node`.
  - `src/vm.rs`: pure-computation NeoVM bytecode executor (`num-bigint` 32-byte bounded integers, constants, control flow, `INITSLOT`/`LD*`/`ST*`, stack ops, `NEWBUFFER`/`MEMCPY`/`CAT`/`SUBSTR`/`LEFT`/`RIGHT`, bitwise, `Array`/`Struct`) with exact pre-`HF_Huyao` opcode pricing (`OPCODE_PRICE_TABLE[op] * exec_fee_factor * 1_000` femtoGAS). Unsupported opcodes (such as `SYSCALL`, `CALLT`, `TRY`/`THROW`, `NEWMAP`) fail closed with `VmVerifyError::UnsupportedOpcode`.
  - `src/lib.rs`: supports `NZKI v1` (112-byte `NZKJ v1` journal, MPT only), `NZKI v2` (160-byte `NZKJ v2` journal binding `exec_fee_factor`, in-circuit NeoVM scripts, `tx_exec_root`, `total_gas_femto`), and `NZKB v1` (1..=64 contiguous chained blocks enforcing `blocks[i].pre_state_root == blocks[i-1].post_state_root` in-circuit).
  - `src/main.rs` + `memory.x`: bare-metal `riscv32im-unknown-none-elf` binary (`--features guest-bin`) with non-overlapping `INPUT` (`0x00200000`), `OUTPUT` (`0x00A00000`), and `RAM` (`0x00A10000`, 57,280 KiB).
- `sp1/` — SP1 `v6.10.0` workspace patching `sha2 = "0.10.9"` to `patch-sha2-0.10.9-sp1-6.10.0`:
  - `guest/`: invokes `neo_zk_guest::prove_any_transition` and commits the 112B/160B `NZKJ` journal; invalid inputs halt nonzero without committing public values.
  - `host/`: CLI supporting `--vkey`, `--execute`, `--prove`, `--mode core|compressed`, `--verify-proof`, `--expected-vkey`, `--input`, `--chain`, `--expected-post-root`, `--save-proof`, and `--check-tamper`.
  - `ncsp-guest/` covers complete small states (`NCSJ`). `ncsp-shard-guest/` proves canonical subtrees (`NCSW`) with a different key. `ncsp-host/` verifies both formats. [Verify a signed NCSP v4 package offline](../docs/NCSP_INDEX_PROOFS.md#verify-an-approved-package-in-one-command) with `sp1/verify_ncsp.py`. The block measurements below apply to `guest/` and `host/`.

## Current Proof Boundary

- **Cryptographically proved in-circuit today**: `NBSW` content-addressed MPT witness integrity, deterministic MPT transitions, multi-block state-root continuity (`NZKB v1`), and supported pure-computation NeoVM script execution (`vm_state`, exact pre-`HF_Huyao` femtoGAS, and `result_stack_hash` bound into `tx_exec_root`).
- **Explicitly out of scope (fails closed)**: `SYSCALL` / native contracts (`OnPersist` / `PostPersist` / contract-driven storage I/O), `CALLT` / `TRY`/`THROW` / `NEWMAP`, `HF_Huyao` dynamic `RunStats` pricing, and Groth16/PLONK BN254 wrapping.

## Verified Measurements (2026-12-19)

- **Pinned SP1 verifying key**: `0x0094bf360e0fa2d33bf3957509c9fa06e4849566f9552d66c77109cd9c2ead3a`
- **Bare-metal `riscv32im-unknown-none-elf` ELF** (`neo-zk-guest --release --features guest-bin`, with `vm.rs` + `NZKI v1/v2` + `NZKB v1`):
  - `.text + .rodata`: `182,370` bytes, `.data`: `0` bytes, `.bss`: `16,777,232` bytes (16 MiB bump heap), undefined symbols: `0`
- **SHA-256 AIR Precompile Speedup (SP1 `v6.10.0`, `riscv64im-succinct-zkvm-elf`, WSL2 `Ubuntu-24.04`)**:

| Workload | Before precompile (cycles) | After precompile (cycles) | Speedup | SHA-256 precompile calls |
| --- | ---: | ---: | ---: | ---: |
| Built-in fixture (`v1` -> `v2` + 2 NeoVM txs) | `167,688` | `102,482` | `1.64x` | `43` extend / `43` compress |
| MainNet Block 1 (`NZKI v1`) | `678,124` | `239,792` | `2.83x` (`-64.6%`) | `124` extend / `124` compress |
| MainNet Block 1 (`NZKI v2`, `PUSH1; PUSH1; ADD; RET`) | — | `251,136` | — | `132` extend / `132` compress |
| MainNet Block 2 (`NZKI v2`, `INITSLOT` + loop + `CALL`/`RET`) | — | `285,632` | — | `138` extend / `138` compress |
| Chained MainNet Block 1→2 (`NZKB v1`, 2 blocks + 2 NeoVM txs) | — | `539,685` | — | `273` extend / `273` compress |

- **Proof Generation & Verification**:

| Workload / Mode | Setup | Prove | Verify | Proof size |
| --- | ---: | ---: | ---: | ---: |
| MainNet Block 1 (`NZKI v1`, `core`, no precompile) | `1,142 ms` | `30,184 ms` | `64 ms` | `2.7M` |
| MainNet Block 1 (`NZKI v1`, `core`, SHA-256 precompile) | `991 ms` | `29,019 ms` | `62 ms` | — |
| Chained Block 1→2 (`NZKB v1`, `compressed`, SHA-256 precompile) | `1,018 ms` | `71,394 ms` | `28 ms` (`27 ms` offline) | `1.3M` |

- **Parity & Security Checks (all passed)**:
  - Exact 1-femtoGAS parity with `NeoSystem`: Block 1 `300,000` femtoGAS (`300` picoGAS), Block 2 `21,840,000` femtoGAS (`21,840` picoGAS)
  - Chained `root0 -> root1 -> root2`: `e881de01... -> 7c66c327... -> 217018d5...`
  - `tx_exec_root`: `79a8b320482058cf1404dad88fe912dc151d5c4230f8dd7414fdf76ac4905fbe`
  - Negative checks: `tamper_checks_passed=true` (trailing byte, tampered witness node, mismatched NeoVM gas, value mutation root delta) and `wrong_vkey_rejected=true`

## Reproducing

```bash
# Host unit tests, clippy, and bare-metal RV32IM ELF
cd zkvm/neo-zk-guest
cargo clippy --lib -- -D warnings
cargo test --lib
cargo build --release --features guest-bin --target riscv32im-unknown-none-elf

# Export real MainNet Block 1 (v2), Block 2 (v2), and chained Block 1->2 (NZKB v1)
NEO_ZK_EXPORT_DIR=/path/to/export \
  cargo test -p neo-system --lib -- stateless_exports_zk_v2_and_chained_nzkb_batch_matching_full_node

# Execute, prove (compressed recursive STARK), and verify offline (Linux/WSL2 with sp1up)
cd zkvm/sp1
CARGO_TARGET_DIR=/tmp/neo-zk-sp1-target cargo run --release -p neo-zk-sp1-host -- --vkey
CARGO_TARGET_DIR=/tmp/neo-zk-sp1-target cargo run --release -p neo-zk-sp1-host -- \
  --prove --mode compressed --input /path/to/export/mainnet_blocks_1_2.nzkb \
  --expected-post-root 217018d55bfd3d2cc67aa8bdf0edbc87f4e0f314856654c902993496534eabd8 \
  --save-proof /tmp/mainnet_blocks_1_2_compressed.sp1proof
CARGO_TARGET_DIR=/tmp/neo-zk-sp1-target cargo run --release -p neo-zk-sp1-host -- \
  --verify-proof /tmp/mainnet_blocks_1_2_compressed.sp1proof \
  --expected-vkey 0x0094bf360e0fa2d33bf3957509c9fa06e4849566f9552d66c77109cd9c2ead3a
```
