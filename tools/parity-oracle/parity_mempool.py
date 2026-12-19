"""MemoryPool behavioral, contract-witness, attribute, conflict, eviction, and churn differential."""

from __future__ import annotations

import hashlib
import json
import random
import struct
from typing import Any

from parity_contracts import _deploy_hash
from parity_extended import bft_and_committee_accounts, build_custom_tx, build_nef3_with_tokens


def _serialize_unsigned(
    api: dict[str, Any],
    signers: list[tuple[bytes, int]],
    script: bytes,
    sys_fee: int,
    net_fee: int,
    valid_until: int,
    nonce: int,
    attributes: list[tuple[int, bytes]] | None = None,
) -> tuple[bytes, bytes]:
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
    raw = bytes(unsigned)
    tx_hash_le = hashlib.sha256(raw).digest()
    return raw, tx_hash_le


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
    extra_witnesses: list[tuple[bytes, bytes]] | None = None,
) -> tuple[bytes, str]:
    sb_cls = api["ScriptBuilder"]
    pub = api["p256_pubkey_compressed"](priv)
    ver = sb_cls().push_bytes(pub).syscall("System.Crypto.CheckSig").to_bytes()
    acct = api["hash160"](ver)
    signers = [(acct, 0x01)] + list(extra_signers)
    unsigned, tx_hash_le = _serialize_unsigned(
        api, signers, script, sys_fee, net_fee, valid_until, nonce, attributes
    )
    msg = struct.pack("<I", api["NETWORK_MAINNET"]) + tx_hash_le
    sig = api["p256_sign_deterministic"](priv, msg)
    inv = sb_cls().push_bytes(sig).to_bytes()

    witnesses = bytearray(api["write_var_int"](len(signers)))
    witnesses.extend(api["write_var_bytes"](inv) + api["write_var_bytes"](ver))
    for i in range(len(extra_signers)):
        if extra_witnesses is not None and i < len(extra_witnesses):
            ei, ev = extra_witnesses[i]
            witnesses.extend(api["write_var_bytes"](ei) + api["write_var_bytes"](ev))
        else:
            witnesses.extend(api["write_var_bytes"](b"") + api["write_var_bytes"](bytes([api["OP"]["PUSHT"]])))

    full = unsigned + bytes(witnesses)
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
        api, priv, [(comm_acct, 0x00)], script, sys_fee, net_fee, valid_until, nonce, attributes=attributes
    )


def _contract_witness_tx(
    api: dict[str, Any],
    contract_hash: bytes,
    extra_signers: list[tuple[bytes, int]],
    script: bytes,
    sys_fee: int,
    net_fee: int,
    valid_until: int,
    nonce: int,
    inv_bytes: bytes = b"",
    attributes: list[tuple[int, bytes]] | None = None,
) -> tuple[bytes, str]:
    signers = [(contract_hash, 0x01)] + list(extra_signers)
    unsigned, tx_hash_le = _serialize_unsigned(
        api, signers, script, sys_fee, net_fee, valid_until, nonce, attributes
    )
    witnesses = bytearray(api["write_var_int"](len(signers)))
    # Contract-account witness has empty verification script.
    witnesses.extend(api["write_var_bytes"](inv_bytes) + api["write_var_bytes"](b""))
    for _ in extra_signers:
        witnesses.extend(api["write_var_bytes"](b"") + api["write_var_bytes"](bytes([api["OP"]["PUSHT"]])))
    return unsigned + bytes(witnesses), "0x" + tx_hash_le[::-1].hex()


def _make_toggle_verify_contract(api: dict[str, Any]) -> tuple[bytes, str]:
    """Contract with verify() reading storage flag 'ok', plus setOk(bool)."""
    sb = api["ScriptBuilder"]
    p_verify = (
        sb()
        .push_str("ok").syscall("System.Storage.GetReadOnlyContext").syscall("System.Storage.Get")
        .op("DUP").op("ISNULL").op("JMPIF", bytes([5])).op("CONVERT", bytes([0x20])).op("RET")
        .op("DROP").op("PUSHT").op("RET")
        .to_bytes()
    )
    off_set = len(p_verify)
    p_set = (
        sb()
        .op("INITSLOT", bytes([0, 1]))
        .op("LDARG0").push_str("ok").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .op("RET")
        .to_bytes()
    )
    code = p_verify + p_set
    nef = build_nef3_with_tokens(api, code, [])
    manifest = json.dumps({
        "name": "ToggleVerify",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [
                {"name": "verify", "parameters": [], "returntype": "Boolean", "offset": 0, "safe": True},
                {"name": "setOk", "parameters": [{"name": "ok", "type": "Boolean"}], "returntype": "Void", "offset": off_set, "safe": False},
            ],
            "events": [],
        },
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": [],
        "extra": None,
    }, separators=(",", ":"))
    return nef, manifest


def _make_height_gate_contract(api: dict[str, Any], ledger_le: bytes, max_height: int) -> tuple[bytes, str]:
    """Contract whose verify() returns Ledger.currentIndex < max_height."""
    sb = api["ScriptBuilder"]
    code = (
        sb()
        .call_contract(ledger_le, "currentIndex", 0x05, [])
        .push_int(max_height)
        .op("LT")
        .op("RET")
        .to_bytes()
    )
    nef = build_nef3_with_tokens(api, code, [])
    manifest = json.dumps({
        "name": f"HeightGate{max_height}",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [
                {"name": "verify", "parameters": [], "returntype": "Boolean", "offset": 0, "safe": True},
            ],
            "events": [],
        },
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": [],
        "extra": None,
    }, separators=(",", ":"))
    return nef, manifest


def _make_fault_verify_contract(api: dict[str, Any]) -> tuple[bytes, str]:
    sb = api["ScriptBuilder"]
    code = sb().op("ABORT").to_bytes()
    nef = build_nef3_with_tokens(api, code, [])
    manifest = json.dumps({
        "name": "FaultVerify",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {"methods": [{"name": "verify", "parameters": [], "returntype": "Boolean", "offset": 0, "safe": True}], "events": []},
        "permissions": [],
        "trusts": [],
        "extra": None,
    }, separators=(",", ":"))
    return nef, manifest


def _make_oracle_cb_contract(api: dict[str, Any], oracle_le: bytes) -> tuple[bytes, str]:
    sb = api["ScriptBuilder"]
    p_req = (
        sb()
        .op("INITSLOT", bytes([0, 1]))
        .call_contract(
            oracle_le,
            "request",
            0x0F,
            [
                lambda s: s.push_str("https://example.com/data"),
                lambda s: s.push_str("$.x"),
                lambda s: s.push_str("cb"),
                lambda s: s.op("PUSHNULL"),
                lambda s: s.push_int(1_0000_0000),
            ],
        )
        .op("DROP")
        .op("RET")
        .to_bytes()
    )
    off_cb = len(p_req)
    p_cb = sb().op("INITSLOT", bytes([0, 4])).op("RET").to_bytes()
    code = p_req + p_cb
    nef = build_nef3_with_tokens(api, code, [])
    manifest = json.dumps({
        "name": "OracleCb",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [
                {"name": "req", "parameters": [{"name": "u", "type": "ByteArray"}], "returntype": "Void", "offset": 0, "safe": False},
                {"name": "cb", "parameters": [
                    {"name": "url", "type": "String"},
                    {"name": "userData", "type": "Any"},
                    {"name": "code", "type": "Integer"},
                    {"name": "result", "type": "ByteArray"},
                ], "returntype": "Void", "offset": off_cb, "safe": False},
            ],
            "events": [],
        },
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": [],
        "extra": None,
    }, separators=(",", ":"))
    return nef, manifest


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
    cm_le = hashes["ContractManagement"]
    ledger_le = hashes["LedgerContract"]
    policy_le = hashes["PolicyContract"]
    notary_le = hashes["Notary"]
    oracle_le = hashes["OracleContract"]
    role_le = hashes["RoleManagement"]
    bft_acct, comm_acct = bft_and_committee_accounts(sb_cls, hash160_fn)

    priv_a, priv_b, priv_c, priv_d = 8101, 8102, 8103, 8104

    def acct_of(p: int) -> bytes:
        pub = api["p256_pubkey_compressed"](p)
        ver = sb_cls().push_bytes(pub).syscall("System.Crypto.CheckSig").to_bytes()
        return hash160_fn(ver)

    acct_a = acct_of(priv_a)
    acct_b = acct_of(priv_b)
    acct_c = acct_of(priv_c)
    acct_d = acct_of(priv_d)

    toggle_nef, toggle_man = _make_toggle_verify_contract(api)
    toggle_hash = _deploy_hash(api, bft_acct, toggle_nef, "ToggleVerify")
    hgate_nef, hgate_man = _make_height_gate_contract(api, ledger_le, 3)
    hgate_hash = _deploy_hash(api, bft_acct, hgate_nef, "HeightGate3")
    fault_nef, fault_man = _make_fault_verify_contract(api)
    fault_hash = _deploy_hash(api, bft_acct, fault_nef, "FaultVerify")
    ocb_nef, ocb_man = _make_oracle_cb_contract(api, oracle_le)
    ocb_hash = _deploy_hash(api, bft_acct, ocb_nef, "OracleCb")

    # Setup block 1: fund accounts + deploy helper contracts + fund ToggleVerify/HeightGate3/Notary + create 1 oracle request
    oracle_pk = api["p256_pubkey_compressed"](8201)
    setup_sb = sb_cls()
    for acct, amt in [
        (acct_a, 5_0000_0000),
        (acct_b, 2_0000_0000),
        (acct_c, 5000_0000),
        (acct_d, 1_0000_0000),
        (comm_acct, 10_0000_0000),
        (toggle_hash, 5_0000_0000),
        (hgate_hash, 5_0000_0000),
        (fault_hash, 2_0000_0000),
    ]:
        setup_sb.call_contract(gas_le, "transfer", call_all, [
            lambda s: s.push_bytes(bft_acct),
            lambda s, target=acct: s.push_bytes(target),
            lambda s, val=amt: s.push_int(val),
            lambda s: s.op("PUSHNULL"),
        ]).op("ASSERT")
    for nef, man in [(toggle_nef, toggle_man), (hgate_nef, hgate_man), (fault_nef, fault_man), (ocb_nef, ocb_man)]:
        setup_sb.call_contract(cm_le, "deploy", call_all, [lambda s, n=nef: s.push_bytes(n), lambda s, m=man: s.push_str(m)]).op("DROP")
    # Designate Oracle role (8) so OracleResponse txs can be tested against an active Oracle request.
    setup_sb.call_contract(role_le, "designateAsRole", call_all, [
        lambda s: s.push_int(8),
        lambda s: s.push_bytes(oracle_pk).push_int(1).op("PACK"),
    ]).op("DROP")
    setup_sb.call_contract(ocb_hash, "req", call_all, [lambda s: s.op("PUSHNULL")]).op("DROP")
    # Deposit GAS into Notary for acct_a until height 5.
    setup_sb.call_contract(gas_le, "transfer", call_all, [
        lambda s: s.push_bytes(bft_acct),
        lambda s: s.push_bytes(notary_le),
        lambda s: s.push_int(5_0000_0000),
        lambda s: s.push_int(5).push_bytes(acct_a).push_int(2).op("PACK"),
    ]).op("ASSERT")
    setup_sb.op("RET")
    tx_setup = build_custom_tx(api, [(bft_acct, 0x80), (comm_acct, 0x80)], setup_sb.to_bytes(), sys_fee=60_0000_0000, net_fee=50_0000, nonce=3100)
    setup_blocks = [{"timestamp": 1_700_000_015_000, "txs": [tx_setup.hex()]}]

    # Fail loudly if the shared setup block ever faults (prevents vacuous passes on unfunded accounts).
    setup_check = cs.call({"op": "exec_blocks", "hardfork": "huyao", "mode": "single", "blocks": setup_blocks})
    setup_tx_res = setup_check["per_block"][1]["tx_results"][0]
    if setup_tx_res["vm_state"] != "HALT":
        failures.append({
            "suite": "mempool",
            "name": "mempool_setup_block_must_halt",
            "diff": f"setup tx faulted: {setup_tx_res}",
        })
        return 1

    ret_script = bytes([api["OP"]["RET"]])
    scenarios: list[tuple[str, str, int, list[dict[str, Any]]]] = []

    def add(name: str, cap: int, steps: list[dict[str, Any]], hf: str = "huyao") -> None:
        scenarios.append((name, hf, cap, steps))

    # --- 1..6: Original core scenarios ---
    tx_low, _ = _signed_tx(api, priv_a, [], ret_script, 0, 500_000, 100, 1)
    tx_mid1, _ = _signed_tx(api, priv_a, [], ret_script, 0, 800_000, 100, 2)
    tx_mid2, _ = _signed_tx(api, priv_a, [], ret_script, 0, 800_000, 100, 3)
    tx_high, _ = _signed_tx(api, priv_b, [], ret_script, 0, 1_500_000, 100, 4)
    tx_hp, _ = _signed_multi_with_committee(api, priv_b, comm_acct, ret_script, 0, 500_000, 100, 5, [(0x01, b"")])
    add("mempool_ordering_and_duplicate", 10, [
        {"action": "try_add", "tx_hex": tx_low.hex()},
        {"action": "try_add", "tx_hex": tx_mid1.hex()},
        {"action": "try_add", "tx_hex": tx_mid2.hex()},
        {"action": "try_add", "tx_hex": tx_high.hex()},
        {"action": "try_add", "tx_hex": tx_hp.hex()},
        {"action": "try_add", "tx_hex": tx_low.hex()},
        {"action": "sorted_verified", "max_count": -1},
        {"action": "sorted_verified", "max_count": 2},
        {"action": "snapshot_state"},
    ])

    tx_c1, _ = _signed_tx(api, priv_a, [], ret_script, 0, 300_000, 100, 11)
    tx_c2, _ = _signed_tx(api, priv_a, [], ret_script, 0, 400_000, 100, 12)
    tx_c3, _ = _signed_tx(api, priv_a, [], ret_script, 0, 500_000, 100, 13)
    tx_c_low, _ = _signed_tx(api, priv_a, [], ret_script, 0, 250_000, 100, 14)
    tx_c_high, _ = _signed_tx(api, priv_b, [], ret_script, 0, 600_000, 100, 15)
    add("mempool_capacity_eviction", 3, [
        {"action": "try_add", "tx_hex": tx_c1.hex()},
        {"action": "try_add", "tx_hex": tx_c2.hex()},
        {"action": "try_add", "tx_hex": tx_c3.hex()},
        {"action": "try_add", "tx_hex": tx_c_low.hex()},
        {"action": "try_add", "tx_hex": tx_c_high.hex()},
        {"action": "try_add", "tx_hex": tx_c1.hex()},
        {"action": "sorted_verified", "max_count": -1},
        {"action": "snapshot_state"},
    ])

    tx_x1, h_x1 = _signed_tx(api, priv_a, [], ret_script, 0, 500_000, 100, 21)
    tx_x2, h_x2 = _signed_tx(api, priv_a, [], ret_script, 0, 600_000, 100, 22)
    h_x1_le = bytes.fromhex(h_x1[2:])[::-1]
    h_x2_le = bytes.fromhex(h_x2[2:])[::-1]
    tx_bad_other_signer, _ = _signed_tx(api, priv_b, [], ret_script, 0, 2_000_000, 100, 23, attributes=[(0x21, h_x1_le)])
    tx_rep_eq, _ = _signed_tx(api, priv_a, [], ret_script, 0, 500_000, 100, 24, attributes=[(0x21, h_x1_le)])
    tx_rep_ok, h_rep_ok = _signed_tx(api, priv_a, [], ret_script, 0, 700_000, 100, 25, attributes=[(0x21, h_x1_le)])
    h_rep_ok_le = bytes.fromhex(h_rep_ok[2:])[::-1]
    tx_multi_low, _ = _signed_tx(api, priv_a, [], ret_script, 0, 1_200_000, 100, 26, attributes=[(0x21, h_rep_ok_le), (0x21, h_x2_le)])
    tx_multi_ok, h_multi_ok = _signed_tx(api, priv_a, [], ret_script, 0, 1_400_000, 100, 27, attributes=[(0x21, h_rep_ok_le), (0x21, h_x2_le)])
    h_multi_ok_le = bytes.fromhex(h_multi_ok[2:])[::-1]
    tx_post_commit_conflict, _ = _signed_tx(api, priv_a, [], ret_script, 0, 2_000_000, 100, 28, attributes=[(0x21, h_multi_ok_le)])
    add("mempool_conflicts_and_persisted_conflict", 10, [
        {"action": "try_add", "tx_hex": tx_x1.hex()},
        {"action": "try_add", "tx_hex": tx_x2.hex()},
        {"action": "try_add", "tx_hex": tx_bad_other_signer.hex()},
        {"action": "try_add", "tx_hex": tx_rep_eq.hex()},
        {"action": "try_add", "tx_hex": tx_rep_ok.hex()},
        {"action": "try_add", "tx_hex": tx_multi_low.hex()},
        {"action": "try_add", "tx_hex": tx_multi_ok.hex()},
        {"action": "snapshot_state"},
        {"action": "persist_block", "txs": [tx_multi_ok.hex()]},
        {"action": "try_add", "tx_hex": tx_multi_ok.hex()},
        {"action": "try_add", "tx_hex": tx_post_commit_conflict.hex()},
        {"action": "snapshot_state"},
    ])

    tx_bal1, _ = _signed_tx(api, priv_c, [], ret_script, 25_000_000, 5_000_000, 10, 31)
    tx_bal2, _ = _signed_tx(api, priv_c, [], ret_script, 20_000_000, 5_000_000, 10, 32)
    tx_bal3_exp2, _ = _signed_tx(api, priv_c, [], ret_script, 10_000_000, 5_000_000, 2, 33)
    tx_other_block, _ = _signed_tx(api, priv_b, [], ret_script, 0, 500_000, 20, 34)
    add("mempool_balance_tracking_and_block_expiry", 10, [
        {"action": "try_add", "tx_hex": tx_bal1.hex()},
        {"action": "try_add", "tx_hex": tx_bal2.hex()},
        {"action": "try_add", "tx_hex": tx_bal3_exp2.hex()},
        {"action": "snapshot_state"},
        {"action": "persist_block", "txs": [tx_other_block.hex()]},
        {"action": "snapshot_state"},
        {"action": "try_add", "tx_hex": tx_bal2.hex()},
    ])

    tx_r1, _ = _signed_tx(api, priv_c, [], ret_script, 0, 10_000_000, 100, 601)
    tx_r2, _ = _signed_tx(api, priv_c, [], ret_script, 0, 12_000_000, 100, 602)
    tx_r3, h_r3 = _signed_tx(api, priv_c, [], ret_script, 0, 20_000_000, 100, 603)
    h_r3_le = bytes.fromhex(h_r3[2:])[::-1]
    tx_block_spend, _ = _signed_tx(api, priv_c, [], ret_script, 0, 25_000_000, 100, 604)
    tx_conflict_r3_other, _ = _signed_tx(api, priv_a, [], ret_script, 0, 30_000_000, 100, 605, attributes=[(0x21, h_r3_le)])
    add("mempool_reverify_balance_drop_and_multi_block", 10, [
        {"action": "try_add", "tx_hex": tx_r1.hex()},
        {"action": "try_add", "tx_hex": tx_r2.hex()},
        {"action": "try_add", "tx_hex": tx_r3.hex()},
        {"action": "snapshot_state"},
        {"action": "persist_block", "txs": [tx_block_spend.hex()]},
        {"action": "snapshot_state"},
        {"action": "try_add", "tx_hex": tx_conflict_r3_other.hex()},
        {"action": "persist_block", "txs": []},
        {"action": "snapshot_state"},
        {"action": "sorted_verified", "max_count": -1},
    ])

    # --- 7..12: Custom contract witness revalidation across blocks ---
    tx_tog_1, _ = _contract_witness_tx(api, toggle_hash, [], ret_script, 0, 20_000_000, 100, 701)
    tx_tog_flip = build_custom_tx(
        api,
        [(bft_acct, 0x80)],
        sb_cls().call_contract(toggle_hash, "setOk", call_all, [lambda s: s.op("PUSHF")]).op("RET").to_bytes(),
        sys_fee=5_0000_0000, net_fee=50_0000, nonce=702,
    )
    tx_tog_restore = build_custom_tx(
        api,
        [(bft_acct, 0x80)],
        sb_cls().call_contract(toggle_hash, "setOk", call_all, [lambda s: s.op("PUSHT")]).op("RET").to_bytes(),
        sys_fee=5_0000_0000, net_fee=50_0000, nonce=703,
    )
    add("contract_witness_toggle_eviction", 10, [
        {"action": "try_add", "tx_hex": tx_tog_1.hex()},
        {"action": "snapshot_state"},
        {"action": "persist_block", "txs": [tx_tog_flip.hex()]},
        {"action": "snapshot_state"},
        {"action": "try_add", "tx_hex": tx_tog_1.hex()},
        {"action": "persist_block", "txs": [tx_tog_restore.hex()]},
        {"action": "try_add", "tx_hex": tx_tog_1.hex()},
        {"action": "snapshot_state"},
    ])

    tx_hg_1, _ = _contract_witness_tx(api, hgate_hash, [], ret_script, 0, 20_000_000, 100, 710)
    add("contract_witness_height_gate_eviction", 10, [
        {"action": "try_add", "tx_hex": tx_hg_1.hex()},
        {"action": "snapshot_state"},
        {"action": "persist_block", "txs": []},  # height 2: still < 3
        {"action": "snapshot_state"},
        {"action": "persist_block", "txs": []},  # height 3: >= 3 -> evicted!
        {"action": "snapshot_state"},
        {"action": "try_add", "tx_hex": tx_hg_1.hex()},
    ])

    tx_fv, _ = _contract_witness_tx(api, fault_hash, [], ret_script, 0, 20_000_000, 100, 720)
    add("contract_witness_fault_rejected", 10, [{"action": "try_add", "tx_hex": tx_fv.hex()}])

    tx_missing_cw, _ = _contract_witness_tx(api, bytes([0x99]) + bytes(19), [], ret_script, 0, 20_000_000, 100, 721)
    add("contract_witness_missing_rejected", 10, [{"action": "try_add", "tx_hex": tx_missing_cw.hex()}])

    # Multiple ToggleVerify txs competing for eviction on flip
    tx_tog_a, _ = _contract_witness_tx(api, toggle_hash, [], ret_script, 0, 25_000_000, 100, 730)
    tx_tog_b, _ = _contract_witness_tx(api, toggle_hash, [], ret_script, 0, 30_000_000, 100, 731)
    add("contract_witness_multi_tx_toggle_evict", 10, [
        {"action": "try_add", "tx_hex": tx_tog_a.hex()},
        {"action": "try_add", "tx_hex": tx_tog_b.hex()},
        {"action": "snapshot_state"},
        {"action": "persist_block", "txs": [tx_tog_flip.hex()]},
        {"action": "snapshot_state"},
    ])

    # --- 13..20: NotaryAssisted attribute & Notary fee matrix ---
    for nkeys, nfee, label in [
        (0, 10_000_000, "nkeys0_ok"),
        (1, 20_000_000, "nkeys1_ok"),
        (1, 100_000, "nkeys1_low_fee"),
        (2, 30_000_000, "nkeys2_ok"),
        (5, 60_000_000, "nkeys5_ok"),
        (5, 5_000_000, "nkeys5_low_fee"),
        (10, 110_000_000, "nkeys10_low_or_ok"),
        (255, 1_000_000, "nkeys255_low_fee"),
    ]:
        tx_na, _ = _signed_tx(
            api, priv_a, [(notary_le, 0x00)], ret_script, 0, nfee, 100, 800 + nkeys + (nfee % 17),
            attributes=[(0x22, bytes([nkeys]))],
            extra_witnesses=[(b"", b"")],
        )
        add(f"notary_assisted_{label}", 10, [
            {"action": "try_add", "tx_hex": tx_na.hex()},
            {"action": "snapshot_state"},
        ])

    # --- 21..26: OracleResponse attribute uniqueness, signer, and code matrix ---
    oracle_resp_payload = lambda rid, code, res: struct.pack("<QB", rid, code) + api["write_var_bytes"](res)  # noqa: E731
    for idx_o, (rid, code, res_bytes, o_nfee, label) in enumerate([
        (99, 0x00, b"{}", 1_000_000, "unknown_req_id"),
        (0, 0x00, b'{"x":1}', 2_000_000, "valid_req_non_oracle_signer"),
        (0, 0x14, b"", 2_000_000, "notfound_non_oracle_signer"),
        (0, 0x18, b"", 2_000_000, "timeout_non_oracle_signer"),
        (0, 0xFF, b"", 2_000_000, "error_non_oracle_signer"),
        (0, 0x00, b"a" * 64, 1_000_000, "valid_req_dup_check"),
    ]):
        tx_or1, _ = _signed_tx(api, priv_a, [], ret_script, 0, o_nfee, 100, 860 + idx_o, attributes=[(0x11, oracle_resp_payload(rid, code, res_bytes))])
        tx_or2, _ = _signed_tx(api, priv_b, [], ret_script, 0, o_nfee + 100_000, 100, 880 + idx_o, attributes=[(0x11, oracle_resp_payload(rid, code, res_bytes))])
        add(f"oracle_response_{label}", 10, [
            {"action": "try_add", "tx_hex": tx_or1.hex()},
            {"action": "try_add", "tx_hex": tx_or2.hex()},
            {"action": "snapshot_state"},
        ])

    # --- 27..34: Single-sender GAS exhaustion cascading downgrade & recovery ---
    for idx_g, spend_amt in enumerate([0, 10_000_000, 25_000_000, 40_000_000, 50_000_000, 60_000_000, 80_000_000, 99_000_000]):
        txs_d = [_signed_tx(api, priv_d, [], ret_script, 15_000_000, 5_000_000 + k * 100_000, 100, 900 + idx_g * 10 + k)[0] for k in range(5)]
        steps_d: list[dict[str, Any]] = [{"action": "try_add", "tx_hex": t.hex()} for t in txs_d]
        steps_d.append({"action": "snapshot_state"})
        if spend_amt > 0:
            tx_sp = build_custom_tx(
                api, [(bft_acct, 0x80)],
                sb_cls().call_contract(gas_le, "transfer", call_all, [
                    lambda s: s.push_bytes(acct_d), lambda s: s.push_bytes(bft_acct),
                    lambda s, v=spend_amt: s.push_int(v), lambda s: s.op("PUSHNULL"),
                ]).op("ASSERT").op("RET").to_bytes(),
                sys_fee=5_0000_0000, net_fee=50_0000, nonce=980 + idx_g,
            )
            # Use acct_d signed spend (or skip if bft can't move acct_d) -> real signed tx from priv_d!
            tx_sp, _ = _signed_tx(api, priv_d, [], ret_script, 0, min(spend_amt, 100_000_000), 100, 980 + idx_g)
            steps_d.append({"action": "persist_block", "txs": [tx_sp.hex()]})
            steps_d.append({"action": "snapshot_state"})
            steps_d.append({"action": "sorted_verified", "max_count": -1})
        add(f"sender_gas_cascade_spend_{spend_amt}", 10, steps_d)

    # --- 35..46: Multi-conflict Conflicts eviction & exact fee formula boundaries ---
    tx_cf_a, h_cf_a = _signed_tx(api, priv_a, [], ret_script, 0, 500_000, 100, 1001)
    tx_cf_b, h_cf_b = _signed_tx(api, priv_a, [], ret_script, 0, 600_000, 100, 1002)
    tx_cf_c, h_cf_c = _signed_tx(api, priv_a, [], ret_script, 0, 700_000, 100, 1003)
    ha, hb, hc = [bytes.fromhex(x[2:])[::-1] for x in (h_cf_a, h_cf_b, h_cf_c)]
    for name_cf, target_attrs, fee_try in [
        ("exact_minus1", [(0x21, ha)], 499_999),
        ("exact_equal", [(0x21, ha)], 500_000),
        ("exact_plus1", [(0x21, ha)], 500_001),
        ("pair_minus1", [(0x21, ha), (0x21, hb)], 1_099_999),
        ("pair_equal", [(0x21, ha), (0x21, hb)], 1_100_000),
        ("pair_plus1", [(0x21, ha), (0x21, hb)], 1_100_001),
        ("triple_minus1", [(0x21, ha), (0x21, hb), (0x21, hc)], 1_799_999),
        ("triple_equal", [(0x21, ha), (0x21, hb), (0x21, hc)], 1_800_000),
        ("triple_plus1", [(0x21, ha), (0x21, hb), (0x21, hc)], 1_800_001),
        ("dup_conflict_attr", [(0x21, ha), (0x21, ha)], 600_000),
        ("unknown_conflict_hash", [(0x21, b"\xab" * 32)], 600_000),
        ("conflict_chain_replace", [(0x21, ha)], 900_000),
    ]:
        tx_rep, _ = _signed_tx(api, priv_a, [], ret_script, 0, fee_try, 100, 1050 + len(name_cf) + fee_try % 31, attributes=target_attrs)
        add(f"conflict_fee_{name_cf}", 10, [
            {"action": "try_add", "tx_hex": tx_cf_a.hex()},
            {"action": "try_add", "tx_hex": tx_cf_b.hex()},
            {"action": "try_add", "tx_hex": tx_cf_c.hex()},
            {"action": "try_add", "tx_hex": tx_rep.hex()},
            {"action": "snapshot_state"},
            {"action": "sorted_verified", "max_count": -1},
        ])

    # --- 47..56: ValidUntilBlock & NotValidBefore off-by-one + Policy block/unblock/fee changes ---
    for vub in (0, 1, 2, 3, 5761, 5762):
        tx_vub, _ = _signed_tx(api, priv_a, [], ret_script, 0, 500_000, vub, 1100 + vub)
        add(f"valid_until_block_{vub}", 10, [
            {"action": "try_add", "tx_hex": tx_vub.hex()},
            {"action": "persist_block", "txs": []},
            {"action": "snapshot_state"},
        ])
    for nvb in (0, 1, 2, 3):
        tx_nvb, _ = _signed_tx(api, priv_a, [], ret_script, 0, 500_000, 100, 1150 + nvb, attributes=[(0x20, struct.pack("<I", nvb))])
        add(f"not_valid_before_{nvb}", 10, [
            {"action": "try_add", "tx_hex": tx_nvb.hex()},
            {"action": "persist_block", "txs": []},
            {"action": "snapshot_state"},
        ])

    # Policy block/unblock acct_a across blocks
    tx_blk_a = build_custom_tx(api, [(bft_acct, 0x80), (comm_acct, 0x80)],
        sb_cls().call_contract(policy_le, "blockAccount", call_all, [lambda s: s.push_bytes(acct_a)]).op("ASSERT").op("RET").to_bytes(),
        sys_fee=5_0000_0000, net_fee=50_0000, nonce=1201)
    tx_unblk_a = build_custom_tx(api, [(bft_acct, 0x80), (comm_acct, 0x80)],
        sb_cls().call_contract(policy_le, "unblockAccount", call_all, [lambda s: s.push_bytes(acct_a)]).op("ASSERT").op("RET").to_bytes(),
        sys_fee=5_0000_0000, net_fee=50_0000, nonce=1202)
    tx_a_normal, _ = _signed_tx(api, priv_a, [], ret_script, 0, 500_000, 100, 1203)
    add("policy_block_unblock_reverify", 10, [
        {"action": "try_add", "tx_hex": tx_a_normal.hex()},
        {"action": "snapshot_state"},
        {"action": "persist_block", "txs": [tx_blk_a.hex()]},
        {"action": "snapshot_state"},
        {"action": "try_add", "tx_hex": tx_a_normal.hex()},
        {"action": "persist_block", "txs": [tx_unblk_a.hex()]},
        {"action": "try_add", "tx_hex": tx_a_normal.hex()},
        {"action": "snapshot_state"},
    ])

    # Policy setFeePerByte raised mid-flight
    tx_raise_fpb = build_custom_tx(api, [(bft_acct, 0x80), (comm_acct, 0x80)],
        sb_cls().call_contract(policy_le, "setFeePerByte", call_all, [lambda s: s.push_int(50_000)]).op("RET").to_bytes(),
        sys_fee=5_0000_0000, net_fee=50_0000, nonce=1210)
    tx_fpb_low, _ = _signed_tx(api, priv_b, [], ret_script, 0, 500_000, 100, 1211)
    tx_fpb_high, _ = _signed_tx(api, priv_b, [], ret_script, 0, 20_000_000, 100, 1212)
    add("policy_fee_per_byte_raise", 10, [
        {"action": "try_add", "tx_hex": tx_fpb_low.hex()},
        {"action": "try_add", "tx_hex": tx_fpb_high.hex()},
        {"action": "persist_block", "txs": [tx_raise_fpb.hex()]},
        {"action": "snapshot_state"},
        {"action": "try_add", "tx_hex": tx_fpb_low.hex()},
    ])

    # HighPriority non-committee rejection + HighPriority vs conflict
    tx_hp_bad, _ = _signed_tx(api, priv_a, [], ret_script, 0, 500_000, 100, 1220, attributes=[(0x01, b"")])
    add("high_priority_non_committee_rejected", 10, [{"action": "try_add", "tx_hex": tx_hp_bad.hex()}])

    tx_hp_c, h_hp_c = _signed_multi_with_committee(api, priv_a, comm_acct, ret_script, 0, 300_000, 100, 1221, [(0x01, b"")])
    tx_hp_replace, _ = _signed_tx(api, priv_a, [], ret_script, 0, 1_500_000, 100, 1222, attributes=[(0x21, bytes.fromhex(h_hp_c[2:])[::-1])])
    add("high_priority_conflict_replacement", 10, [
        {"action": "try_add", "tx_hex": tx_hp_c.hex()},
        {"action": "try_add", "tx_hex": tx_hp_replace.hex()},
        {"action": "snapshot_state"},
        {"action": "sorted_verified", "max_count": -1},
    ])

    # --- 61..85: 25 seeded randomized churn fuzz scenarios across capacities & hardforks ---
    # Note: official C# v3.11.3 MemoryPool.cs:651 throws DivideByZeroException when
    # MemoryPoolMaxTransactions < 10 (RebroadcastMultiplierThreshold = Capacity / 10 == 0),
    # so churn capacities start at 10.
    for s_idx in range(25):
        cap = rng.choice([10, 12, 15])
        hf = rng.choice(["faun", "gorgon", "huyao"])
        rand_pool: list[tuple[bytes, str]] = []
        for k in range(20):
            p = rng.choice([priv_a, priv_b, priv_c, priv_d])
            nf = rng.choice([150_000, 300_000, 450_000, 700_000, 1_100_000, 1_600_000])
            sf = rng.choice([0, 2_000_000, 5_000_000])
            vub = rng.choice([2, 3, 4, 20, 100])
            attrs = []
            if rand_pool and rng.random() < 0.35:
                target_h = rng.choice(rand_pool)[1]
                attrs.append((0x21, bytes.fromhex(target_h[2:])[::-1]))
            if rng.random() < 0.2:
                attrs.append((0x20, struct.pack("<I", rng.choice([0, 1, 2, 3]))))
            txb, txh = _signed_tx(api, p, [], ret_script, sf, nf, vub, 2000 + s_idx * 50 + k, attributes=attrs)
            rand_pool.append((txb, txh))
        steps_r: list[dict[str, Any]] = []
        for _ in range(22):
            c = rng.random()
            if c < 0.68:
                steps_r.append({"action": "try_add", "tx_hex": rng.choice(rand_pool)[0].hex()})
            elif c < 0.84:
                steps_r.append({"action": "sorted_verified", "max_count": rng.choice([-1, 1, 2, 4])})
            else:
                steps_r.append({"action": "persist_block", "txs": []})
            steps_r.append({"action": "snapshot_state"})
        add(f"mempool_churn_{s_idx:02d}_{hf}_cap{cap}", cap, steps_r, hf=hf)

    for sname, hf, cap, steps in scenarios:
        req = {
            "op": "mempool_sim",
            "hardfork": hf,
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
        elif sname == "mempool_ordering_and_duplicate":
            snap = rs_res["results"][-1]
            # tx_hp uses placeholder PUSHT witness for mainnet committee; the 4 signed txs must all succeed.
            if snap.get("verified_count", 0) < 4:
                failures.append({
                    "suite": "mempool",
                    "name": f"{sname}_non_vacuous",
                    "diff": f"expected >=4 verified txs, got {snap}",
                })

    return len(scenarios)
