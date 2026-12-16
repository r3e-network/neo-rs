"""MemoryPool behavioral, conflict replacement, eviction, and ordering differential."""

from __future__ import annotations

import hashlib
import random
import struct
from typing import Any

from parity_extended import bft_and_committee_accounts, build_custom_tx


def _signed_tx(
    api: dict[str, Any],
    priv: int,
    extra_signers: list[tuple[bytes, int]],
    script: bytes,
    sys_fee: int,
    net_fee: int,
    valid_until: int,
    nonce: int,
    attributes: list[tuple[int, bytes]] | None = None,
) -> tuple[bytes, str]:
    sb_cls = api["ScriptBuilder"]
    pub = api["p256_pubkey_compressed"](priv)
    ver = sb_cls().push_bytes(pub).syscall("System.Crypto.CheckSig").to_bytes()
    acct = api["hash160"](ver)
    signers = [(acct, 0x01)] + list(extra_signers)
    attrs = attributes or []

    unsigned = (
        bytearray([0])
        + struct.pack("<IqqI", nonce, sys_fee, net_fee, valid_until)
        + api["write_var_int"](len(signers))
    )
    for a, sc in signers:
        unsigned.extend(a)
        unsigned.append(sc)
    unsigned.extend(api["write_var_int"](len(attrs)))
    for at, ap in attrs:
        unsigned.append(at)
        unsigned.extend(ap)
    unsigned.extend(api["write_var_bytes"](script))

    tx_hash_le = hashlib.sha256(hashlib.sha256(bytes(unsigned)).digest()).digest()
    msg = struct.pack("<I", api["NETWORK_MAINNET"]) + tx_hash_le
    sig = api["p256_sign_deterministic"](priv, msg)
    inv = sb_cls().push_bytes(sig).to_bytes()

    witnesses = bytearray(api["write_var_int"](len(signers)))
    witnesses.extend(api["write_var_bytes"](inv) + api["write_var_bytes"](ver))
    for _ in extra_signers:
        witnesses.extend(api["write_var_bytes"](b"") + api["write_var_bytes"](bytes([api["OP"]["PUSHT"]])))

    full = bytes(unsigned) + bytes(witnesses)
    return full, "0x" + tx_hash_le[::-1].hex()


def _signed_multi_with_committee(
    api: dict[str, Any],
    priv: int,
    comm_acct: bytes,
    script: bytes,
    sys_fee: int,
    net_fee: int,
    valid_until: int,
    nonce: int,
    attributes: list[tuple[int, bytes]],
) -> tuple[bytes, str]:
    return _signed_tx(
        api,
        priv,
        [(comm_acct, 0x00)],
        script,
        sys_fee,
        net_fee,
        valid_until,
        nonce,
        attributes=attributes,
    )


def suite_mempool(
    api: dict[str, Any],
    cs: Any,
    rs: Any,
    hashes: dict[str, bytes],
    failures: list[dict[str, Any]],
    rng: random.Random,
) -> int:
    sb_cls = api["ScriptBuilder"]
    hash160_fn = api["hash160"]
    call_all = api["CALL_ALL"]
    gas_le = hashes["GasToken"]
    bft_acct, comm_acct = bft_and_committee_accounts(sb_cls, hash160_fn)

    priv_a, priv_b, priv_c = 8101, 8102, 8103

    def acct_of(p: int) -> bytes:
        pub = api["p256_pubkey_compressed"](p)
        ver = sb_cls().push_bytes(pub).syscall("System.Crypto.CheckSig").to_bytes()
        return hash160_fn(ver)

    acct_a = acct_of(priv_a)
    acct_b = acct_of(priv_b)
    acct_c = acct_of(priv_c)

    # Setup block 1: fund acct_a (5 GAS), acct_b (2 GAS), acct_c (0.5 GAS) and committee (10 GAS)
    setup_sb = sb_cls()
    for acct, amt in [
        (acct_a, 5_0000_0000),
        (acct_b, 2_0000_0000),
        (acct_c, 5000_0000),
        (comm_acct, 10_0000_0000),
    ]:
        setup_sb.call_contract(gas_le, "transfer", call_all, [
            lambda s: s.push_bytes(bft_acct),
            lambda s, target=acct: s.push_bytes(target),
            lambda s, val=amt: s.push_int(val),
            lambda s: s.op("PUSHNULL"),
        ]).op("ASSERT")
    setup_sb.op("RET")
    tx_setup = build_custom_tx(api, [(bft_acct, 0x80), (comm_acct, 0x80)], setup_sb.to_bytes(), sys_fee=5_0000_0000, net_fee=50_0000, nonce=3100)
    setup_blocks = [{"timestamp": 1_700_000_015_000, "txs": [tx_setup.hex()]}]

    ret_script = bytes([api["OP"]["RET"]])
    scenarios: list[tuple[str, int, list[dict[str, Any]]]] = []

    # Scenario 1: Priority ordering (fee_per_byte, network_fee, HighPriority, descending hash tie-break)
    tx_low, _ = _signed_tx(api, priv_a, [], ret_script, 0, 200_000, 100, 1)
    tx_mid1, _ = _signed_tx(api, priv_a, [], ret_script, 0, 500_000, 100, 2)
    tx_mid2, _ = _signed_tx(api, priv_a, [], ret_script, 0, 500_000, 100, 3)  # same size/fee -> hash tie-break!
    tx_high, _ = _signed_tx(api, priv_b, [], ret_script, 0, 1_500_000, 100, 4)
    tx_hp, _ = _signed_multi_with_committee(api, priv_b, comm_acct, ret_script, 0, 200_000, 100, 5, [(0x01, b"")])
    scenarios.append((
        "mempool_ordering_and_duplicate",
        10,
        [
            {"action": "try_add", "tx_hex": tx_low.hex()},
            {"action": "try_add", "tx_hex": tx_mid1.hex()},
            {"action": "try_add", "tx_hex": tx_mid2.hex()},
            {"action": "try_add", "tx_hex": tx_high.hex()},
            {"action": "try_add", "tx_hex": tx_hp.hex()},
            {"action": "try_add", "tx_hex": tx_low.hex()},  # AlreadyInPool
            {"action": "sorted_verified", "max_count": -1},
            {"action": "sorted_verified", "max_count": 2},
            {"action": "snapshot_state"},
        ],
    ))

    # Scenario 2: Capacity=3 eviction + OutOfMemory rejection when below min fee
    tx_c1, _ = _signed_tx(api, priv_a, [], ret_script, 0, 300_000, 100, 11)
    tx_c2, _ = _signed_tx(api, priv_a, [], ret_script, 0, 400_000, 100, 12)
    tx_c3, _ = _signed_tx(api, priv_a, [], ret_script, 0, 500_000, 100, 13)
    tx_c_low, _ = _signed_tx(api, priv_a, [], ret_script, 0, 250_000, 100, 14)   # OutOfMemory
    tx_c_high, _ = _signed_tx(api, priv_b, [], ret_script, 0, 600_000, 100, 15)  # evicts tx_c1
    scenarios.append((
        "mempool_capacity_eviction",
        3,
        [
            {"action": "try_add", "tx_hex": tx_c1.hex()},
            {"action": "try_add", "tx_hex": tx_c2.hex()},
            {"action": "try_add", "tx_hex": tx_c3.hex()},
            {"action": "try_add", "tx_hex": tx_c_low.hex()},
            {"action": "try_add", "tx_hex": tx_c_high.hex()},
            {"action": "try_add", "tx_hex": tx_c1.hex()},  # was evicted, can re-enter only if fee > min
            {"action": "sorted_verified", "max_count": -1},
            {"action": "snapshot_state"},
        ],
    ))

    # Scenario 3: Conflicts replacement (single, equal/lower fee fail, multi-conflict sum, different signer blocked, on-chain conflict)
    tx_x1, h_x1 = _signed_tx(api, priv_a, [], ret_script, 0, 500_000, 100, 21)
    tx_x2, h_x2 = _signed_tx(api, priv_a, [], ret_script, 0, 600_000, 100, 22)
    h_x1_le = bytes.fromhex(h_x1[2:])[::-1]
    h_x2_le = bytes.fromhex(h_x2[2:])[::-1]
    tx_bad_other_signer, _ = _signed_tx(api, priv_b, [], ret_script, 0, 2_000_000, 100, 23, attributes=[(0x21, h_x1_le)])
    tx_rep_eq, _ = _signed_tx(api, priv_a, [], ret_script, 0, 500_000, 100, 24, attributes=[(0x21, h_x1_le)])
    tx_rep_ok, h_rep_ok = _signed_tx(api, priv_a, [], ret_script, 0, 700_000, 100, 25, attributes=[(0x21, h_x1_le)])
    h_rep_ok_le = bytes.fromhex(h_rep_ok[2:])[::-1]
    # Multi-conflict referencing BOTH h_rep_ok (700k) and h_x2 (600k): sum=1.3M; 1.2M fails, 1.4M succeeds!
    tx_multi_low, _ = _signed_tx(api, priv_a, [], ret_script, 0, 1_200_000, 100, 26, attributes=[(0x21, h_rep_ok_le), (0x21, h_x2_le)])
    tx_multi_ok, h_multi_ok = _signed_tx(api, priv_a, [], ret_script, 0, 1_400_000, 100, 27, attributes=[(0x21, h_rep_ok_le), (0x21, h_x2_le)])
    h_multi_ok_le = bytes.fromhex(h_multi_ok[2:])[::-1]
    tx_post_commit_conflict, _ = _signed_tx(api, priv_a, [], ret_script, 0, 2_000_000, 100, 28, attributes=[(0x21, h_multi_ok_le)])
    scenarios.append((
        "mempool_conflicts_and_persisted_conflict",
        10,
        [
            {"action": "try_add", "tx_hex": tx_x1.hex()},
            {"action": "try_add", "tx_hex": tx_x2.hex()},
            {"action": "try_add", "tx_hex": tx_bad_other_signer.hex()},
            {"action": "try_add", "tx_hex": tx_rep_eq.hex()},
            {"action": "try_add", "tx_hex": tx_rep_ok.hex()},
            {"action": "try_add", "tx_hex": tx_multi_low.hex()},
            {"action": "try_add", "tx_hex": tx_multi_ok.hex()},
            {"action": "snapshot_state"},
            {"action": "persist_block", "txs": [tx_multi_ok.hex()]},
            {"action": "try_add", "tx_hex": tx_multi_ok.hex()},  # AlreadyExists
            {"action": "try_add", "tx_hex": tx_post_commit_conflict.hex()},  # HasConflicts on chain
            {"action": "snapshot_state"},
        ],
    ))

    # Scenario 4: Balance exhaustion across pooled txs + UpdatePoolForBlockPersisted expiry/reverify
    # acct_c has 50,000,000 (0.5 GAS): tx_c_bal1 (30M total) succeeds, tx_c_bal2 (25M) InsufficientFunds,
    # tx_c_ok (15M, validUntil=2) succeeds, then persist block 2 -> expires tx_c_ok (validUntil<=2) while keeping tx_c_bal1!
    tx_bal1, _ = _signed_tx(api, priv_c, [], ret_script, 25_000_000, 5_000_000, 10, 31)
    tx_bal2, _ = _signed_tx(api, priv_c, [], ret_script, 20_000_000, 5_000_000, 10, 32)
    tx_bal3_exp2, _ = _signed_tx(api, priv_c, [], ret_script, 10_000_000, 5_000_000, 2, 33)
    tx_other_block, _ = _signed_tx(api, priv_b, [], ret_script, 0, 500_000, 20, 34)
    scenarios.append((
        "mempool_balance_tracking_and_block_expiry",
        10,
        [
            {"action": "try_add", "tx_hex": tx_bal1.hex()},
            {"action": "try_add", "tx_hex": tx_bal2.hex()},
            {"action": "try_add", "tx_hex": tx_bal3_exp2.hex()},
            {"action": "snapshot_state"},
            {"action": "persist_block", "txs": [tx_other_block.hex()]},  # height becomes 2 -> tx_bal3_exp2 expires on reverify!
            {"action": "snapshot_state"},
            {"action": "try_add", "tx_hex": tx_bal2.hex()},  # Still InsufficientFunds (tx_bal1 holds 30M)
        ],
    ))

    # Scenario 5: Seeded randomized mempool churn with capacity=4, conflicts, blocks, and queries
    rand_pool: list[tuple[bytes, str]] = []
    for k in range(18):
        p = rng.choice([priv_a, priv_b, priv_c])
        nf = rng.choice([150_000, 300_000, 450_000, 700_000, 1_100_000])
        sf = rng.choice([0, 5_000_000])
        vub = rng.choice([2, 3, 20, 100])
        attrs = []
        if rand_pool and rng.random() < 0.35:
            target_h = rng.choice(rand_pool)[1]
            attrs.append((0x21, bytes.fromhex(target_h[2:])[::-1]))
        txb, txh = _signed_tx(api, p, [], ret_script, sf, nf, vub, 500 + k, attributes=attrs)
        rand_pool.append((txb, txh))

    rand_steps: list[dict[str, Any]] = []
    for _ in range(30):
        choice = rng.random()
        if choice < 0.7:
            txb, _ = rng.choice(rand_pool)
            rand_steps.append({"action": "try_add", "tx_hex": txb.hex()})
        elif choice < 0.85:
            rand_steps.append({"action": "sorted_verified", "max_count": rng.choice([-1, 2, 4])})
        else:
            rand_steps.append({"action": "persist_block", "txs": []})
        rand_steps.append({"action": "snapshot_state"})
    scenarios.append(("mempool_seeded_fuzz_churn", 4, rand_steps))

    # Scenario 6: Reverification order & balance re-check across multiple persisted blocks
    tx_r1, _ = _signed_tx(api, priv_c, [], ret_script, 0, 10_000_000, 100, 601)
    tx_r2, _ = _signed_tx(api, priv_c, [], ret_script, 0, 12_000_000, 100, 602)
    tx_r3, h_r3 = _signed_tx(api, priv_c, [], ret_script, 0, 20_000_000, 100, 603)
    h_r3_le = bytes.fromhex(h_r3[2:])[::-1]
    tx_block_spend, _ = _signed_tx(api, priv_c, [], ret_script, 0, 25_000_000, 100, 604)
    # After tx_block_spend persists, acct_c has 25M remaining -> tx_r3 (20M) + tx_r2 (12M) > 25M!
    # Also include a conflict with tx_r3 added before/after block persist.
    tx_conflict_r3_other, _ = _signed_tx(api, priv_a, [], ret_script, 0, 30_000_000, 100, 605, attributes=[(0x21, h_r3_le)])
    scenarios.append((
        "mempool_reverify_balance_drop_and_multi_block",
        10,
        [
            {"action": "try_add", "tx_hex": tx_r1.hex()},
            {"action": "try_add", "tx_hex": tx_r2.hex()},
            {"action": "try_add", "tx_hex": tx_r3.hex()},
            {"action": "snapshot_state"},
            {"action": "persist_block", "txs": [tx_block_spend.hex()]},
            {"action": "snapshot_state"},
            {"action": "try_add", "tx_hex": tx_conflict_r3_other.hex()},  # Different signer -> allowed if r3 evicted, or HasConflicts if r3 kept!
            {"action": "persist_block", "txs": []},
            {"action": "snapshot_state"},
            {"action": "sorted_verified", "max_count": -1},
        ],
    ))

    for sname, cap, steps in scenarios:
        req = {
            "op": "mempool_sim",
            "hardfork": "huyao",
            "max_transactions": cap,
            "blocks": setup_blocks,
            "steps": steps,
        }
        cs_res = cs.call(req)
        rs_res = rs.call(req)
        diff = api["first_diff"](cs_res, rs_res)
        if diff is not None:
            failures.append({
                "suite": "mempool",
                "name": sname,
                "diff": diff,
                "csharp": cs_res,
                "rust": rs_res,
            })

    return len(scenarios)
