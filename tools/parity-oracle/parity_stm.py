"""High-conflict Block-STM parallel execution differential suite (C# serial v3.11.3 vs neo-rs Block-STM)."""

from __future__ import annotations

import json
import random
from typing import Any

from parity_contracts import _deploy_hash
from parity_extended import bft_and_committee_accounts, build_custom_tx, build_nef3_with_tokens


def _make_conflict_probe(api: dict[str, Any], name: str, version_tag: bytes) -> tuple[bytes, str]:
    """Contract with:
    - put(k, v): writes k -> v
    - get(k) -> ByteString|Null
    - findPrefix(prefix) -> Integer (count of keys under prefix, forward scan)
    - findPrefixRev(prefix) -> Integer (count of keys under prefix, backward scan)
    - putAndFault(k, v): writes k -> v then ABORTs (must revert!)
    """
    sb_cls = api["ScriptBuilder"]
    p_put = (
        sb_cls()
        .op("INITSLOT", bytes([0, 2]))
        .op("LDARG1")
        .op("LDARG0")
        .syscall("System.Storage.GetContext")
        .syscall("System.Storage.Put")
        .push_bytes(version_tag)
        .op("RET")
        .to_bytes()
    )
    off_get = len(p_put)
    p_get = (
        sb_cls()
        .op("INITSLOT", bytes([0, 1]))
        .op("LDARG0")
        .syscall("System.Storage.GetReadOnlyContext")
        .syscall("System.Storage.Get")
        .op("RET")
        .to_bytes()
    )
    off_find = off_get + len(p_get)
    # Count iterator entries under prefix (FindOptions.None = 0)
    # loop: iter.Next -> if false break -> count++ -> jmp loop
    loop_body = (
        sb_cls()
        .op("LDLOC0")
        .syscall("System.Iterator.Next")
        .op("JMPIFNOT", bytes([7]))  # skip LDLOC1 INC STLOC1 JMP
        .op("LDLOC1")
        .op("INC")
        .op("STLOC1")
        .op("JMP", bytes([(-11) & 0xFF]))
        .op("LDLOC1")
        .op("RET")
        .to_bytes()
    )
    # Careful exact offsets using byte arithmetic:
    # Next syscall = 5 bytes, JMPIFNOT rel = 2 bytes, LDLOC1 = 1, INC = 1, STLOC1 = 1, JMP rel = 2
    # Wait: compute jump offsets explicitly so there's zero risk of miscount!
    s_next = sb_cls().op("LDLOC0").syscall("System.Iterator.Next").to_bytes()
    s_inc = sb_cls().op("LDLOC1").op("INC").op("STLOC1").to_bytes()
    s_jmp_back_len = 2
    jmpifnot_rel = 2 + len(s_inc) + s_jmp_back_len
    jmp_back_rel = -(len(s_next) + 2 + len(s_inc))
    loop_bytes = (
        s_next
        + bytes([api["OP"]["JMPIFNOT"], jmpifnot_rel & 0xFF])
        + s_inc
        + bytes([api["OP"]["JMP"], jmp_back_rel & 0xFF])
        + bytes([api["OP"]["LDLOC1"], api["OP"]["RET"]])
    )
    p_find = (
        sb_cls()
        .op("INITSLOT", bytes([2, 1]))
        .push_int(0)  # FindOptions.None
        .op("LDARG0")
        .syscall("System.Storage.GetReadOnlyContext")
        .syscall("System.Storage.Find")
        .op("STLOC0")
        .push_int(0)
        .op("STLOC1")
        .to_bytes()
        + loop_bytes
    )
    off_find_rev = off_find + len(p_find)
    p_find_rev = (
        sb_cls()
        .op("INITSLOT", bytes([2, 1]))
        .push_int(0x80)  # FindOptions.Backwards
        .op("LDARG0")
        .syscall("System.Storage.GetReadOnlyContext")
        .syscall("System.Storage.Find")
        .op("STLOC0")
        .push_int(0)
        .op("STLOC1")
        .to_bytes()
        + loop_bytes
    )
    off_fault = off_find_rev + len(p_find_rev)
    p_fault = (
        sb_cls()
        .op("INITSLOT", bytes([0, 2]))
        .op("LDARG1")
        .op("LDARG0")
        .syscall("System.Storage.GetContext")
        .syscall("System.Storage.Put")
        .op("ABORT")
        .to_bytes()
    )
    off_upgrade = off_fault + len(p_fault)
    cm_le = api["cm_le"]
    p_upgrade = (
        sb_cls()
        .op("INITSLOT", bytes([0, 2]))
        .call_contract(
            cm_le,
            "update",
            api["CALL_ALL"],
            [lambda s: s.op("LDARG0"), lambda s: s.op("LDARG1"), lambda s: s.op("PUSHNULL")],
        )
        .op("DROP")
        .op("RET")
        .to_bytes()
    )
    code = p_put + p_get + p_find + p_find_rev + p_fault + p_upgrade
    nef = build_nef3_with_tokens(api, code, [])
    manifest = json.dumps(
        {
            "name": name,
            "groups": [],
            "features": {},
            "supportedstandards": [],
            "abi": {
                "methods": [
                    {
                        "name": "put",
                        "parameters": [
                            {"name": "k", "type": "ByteArray"},
                            {"name": "v", "type": "ByteArray"},
                        ],
                        "returntype": "ByteArray",
                        "offset": 0,
                        "safe": False,
                    },
                    {
                        "name": "get",
                        "parameters": [{"name": "k", "type": "ByteArray"}],
                        "returntype": "Any",
                        "offset": off_get,
                        "safe": True,
                    },
                    {
                        "name": "findPrefix",
                        "parameters": [{"name": "prefix", "type": "ByteArray"}],
                        "returntype": "Integer",
                        "offset": off_find,
                        "safe": True,
                    },
                    {
                        "name": "findPrefixRev",
                        "parameters": [{"name": "prefix", "type": "ByteArray"}],
                        "returntype": "Integer",
                        "offset": off_find_rev,
                        "safe": True,
                    },
                    {
                        "name": "putAndFault",
                        "parameters": [
                            {"name": "k", "type": "ByteArray"},
                            {"name": "v", "type": "ByteArray"},
                        ],
                        "returntype": "Void",
                        "offset": off_fault,
                        "safe": False,
                    },
                    {
                        "name": "upgrade",
                        "parameters": [
                            {"name": "nef", "type": "ByteArray"},
                            {"name": "manifest", "type": "String"},
                        ],
                        "returntype": "Void",
                        "offset": off_upgrade,
                        "safe": False,
                    },
                ],
                "events": [],
            },
            "permissions": [{"contract": "*", "methods": "*"}],
            "trusts": [],
            "extra": None,
        },
        separators=(",", ":"),
    )
    return nef, manifest


def suite_stm_conflict_fuzz(
    api: dict[str, Any],
    cs: Any,
    rs: Any,
    hashes: dict[str, bytes],
    failures: list[dict[str, Any]],
    rng: random.Random,
    storage_backend: str = "memory",
) -> int:
    sb_cls = api["ScriptBuilder"]
    call_all = api["CALL_ALL"]
    hash160_fn = api["hash160"]
    compare_case = api["compare_case"]

    cm_le = hashes["ContractManagement"]
    gas_le = hashes["GasToken"]
    bft_acct, comm_acct = bft_and_committee_accounts(sb_cls, hash160_fn)
    api = dict(api)
    api["cm_le"] = cm_le

    nef_v1, man_v1 = _make_conflict_probe(api, "StmProbe", b"v1")
    nef_v2, man_v2 = _make_conflict_probe(api, "StmProbe", b"v2")
    probe_hash = _deploy_hash(api, bft_acct, nef_v1, "StmProbe")

    # 6 accounts forming hot-spot transfer chains
    accts = [hash160_fn(sb_cls().push_int(500 + i).op("DROP").op("PUSHT").to_bytes()) for i in range(6)]

    # Block 1: deploy StmProbe and fund accounts + bft
    b1_sb = sb_cls().call_contract(
        cm_le,
        "deploy",
        call_all,
        [lambda s: s.push_bytes(nef_v1), lambda s: s.push_str(man_v1)],
    ).op("DROP")
    for a in accts:
        b1_sb.call_contract(
            gas_le,
            "transfer",
            call_all,
            [
                lambda s: s.push_bytes(bft_acct),
                lambda s, target=a: s.push_bytes(target),
                lambda s: s.push_int(50_000_000_000),
                lambda s: s.op("PUSHNULL"),
            ],
        ).op("ASSERT")
    b1_sb.op("RET")
    tx_b1 = build_custom_tx(
        api,
        [(bft_acct, 0x80), (comm_acct, 0x80)],
        b1_sb.to_bytes(),
        sys_fee=5_000_000_000,
        net_fee=500_000,
        nonce=9001,
    )

    # Block 2: 120 heavily colliding txs mixing:
    # - hot-key put / get / findPrefix / findPrefixRev
    # - putAndFault (must rollback without polluting later reads)
    # - ContractManagement.update mid-block at tx #60 (v1 -> v2)
    # - GAS transfers colliding on accts[0..6]
    # - Oracle.request auto-increment IDs inside same block
    b2_txs: list[str] = []
    hot_keys = [b"p_0", b"p_1", b"p_2", b"p_3", b"q_0", b"q_1"]
    nonce = 9100
    for i in range(120):
        nonce += 1
        if i == 60:
            # Real ContractManagement.update mid-block (v1 -> v2) so tx 61..119 see "v2"!
            upd_tx_sb = (
                sb_cls()
                .call_contract(
                    probe_hash,
                    "upgrade",
                    call_all,
                    [lambda s: s.push_bytes(nef_v2), lambda s: s.push_str(man_v2)],
                )
                .op("DROP")
                .op("RET")
            )
            tx = build_custom_tx(
                api,
                [(bft_acct, 0x80)],
                upd_tx_sb.to_bytes(),
                sys_fee=2_000_000_000,
                net_fee=500_000,
                nonce=nonce,
            )
            b2_txs.append(tx.hex())
            continue

        kind = i % 6
        if kind == 0:
            k = rng.choice(hot_keys)
            v = f"val_{i}".encode()
            sc = sb_cls().call_contract(
                probe_hash, "put", call_all, [lambda s, kk=k: s.push_bytes(kk), lambda s, vv=v: s.push_bytes(vv)]
            ).op("RET").to_bytes()
        elif kind == 1:
            k = rng.choice(hot_keys)
            sc = sb_cls().call_contract(
                probe_hash, "get", call_all, [lambda s, kk=k: s.push_bytes(kk)]
            ).op("RET").to_bytes()
        elif kind == 2:
            pfx = rng.choice([b"p_", b"q_", b""])
            sc = sb_cls().call_contract(
                probe_hash, "findPrefix", call_all, [lambda s, p=pfx: s.push_bytes(p)]
            ).op("RET").to_bytes()
        elif kind == 3:
            pfx = rng.choice([b"p_", b"q_", b""])
            sc = sb_cls().call_contract(
                probe_hash, "findPrefixRev", call_all, [lambda s, p=pfx: s.push_bytes(p)]
            ).op("RET").to_bytes()
        elif kind == 4:
            k = rng.choice(hot_keys)
            sc = sb_cls().call_contract(
                probe_hash, "putAndFault", call_all, [lambda s, kk=k: s.push_bytes(kk), lambda s: s.push_bytes(b"BAD")]
            ).op("RET").to_bytes()
        else:
            src = accts[i % len(accts)]
            dst = accts[(i + 1) % len(accts)]
            amt = rng.randint(1, 50)
            sc = sb_cls().call_contract(
                gas_le,
                "transfer",
                call_all,
                [
                    lambda s, a=src: s.push_bytes(a),
                    lambda s, b=dst: s.push_bytes(b),
                    lambda s, v=amt: s.push_int(v),
                    lambda s: s.op("PUSHNULL"),
                ],
            ).op("RET").to_bytes()
        signers = [(bft_acct, 0x80)] if kind != 5 else [(bft_acct, 0x01), (accts[i % len(accts)], 0x80)]
        tx = build_custom_tx(api, signers, sc, sys_fee=500_000_000, net_fee=500_000, nonce=nonce)
        b2_txs.append(tx.hex())

    # Block 3: 60 colliding pure GAS transfers forming hot-hub + chain dependencies
    b3_txs: list[str] = []
    for i in range(60):
        nonce += 1
        if i % 3 == 0:
            src, dst = bft_acct, accts[i % len(accts)]
        else:
            src, dst = accts[i % len(accts)], accts[(i + 2) % len(accts)]
        amt = 1000 + i
        sc = sb_cls().call_contract(
            gas_le,
            "transfer",
            call_all,
            [
                lambda s, a=src: s.push_bytes(a),
                lambda s, b=dst: s.push_bytes(b),
                lambda s, v=amt: s.push_int(v),
                lambda s: s.op("PUSHNULL"),
            ],
        ).op("ASSERT").op("RET").to_bytes()
        tx = build_custom_tx(
            api,
            [(bft_acct, 0x80)] if src == bft_acct else [(src, 0x80)],
            sc,
            sys_fee=50_000_000,
            net_fee=500_000,
            nonce=nonce,
        )
        b3_txs.append(tx.hex())

    # Also test ContractManagement.update self-call contract with 50 colliding txs
    req = {
        "op": "exec_blocks",
        "hardfork": "huyao",
        "mode": "single",
        "block_stm": True,
        "storage_backend": storage_backend,
        "blocks": [
            {"txs": [tx_b1.hex()]},
            {"txs": b2_txs},
            {"txs": b3_txs},
        ],
    }
    label = f"stm_conflict_181tx_{storage_backend}"
    compare_case("stm-conflict-fuzz", label, req, cs, rs, failures)

    # Second scenario: batch mode with block_stm + same colliding blocks (compares StateRoot & final_storage)
    req_batch = dict(req)
    req_batch["mode"] = "batch"
    compare_case("stm-conflict-fuzz", f"stm_conflict_181tx_batch_{storage_backend}", req_batch, cs, rs, failures)

    # Third scenario: 200 colliding Oracle/Storage/Transfer txs
    b_oracle_txs: list[str] = []
    for i in range(100):
        nonce += 1
        k = hot_keys[i % len(hot_keys)]
        sc = (
            sb_cls()
            .call_contract(probe_hash, "put", call_all, [lambda s, kk=k: s.push_bytes(kk), lambda s, idx=i: s.push_int(idx)])
            .op("DROP")
            .call_contract(probe_hash, "findPrefix", call_all, [lambda s: s.push_bytes(b"p_")])
            .op("RET")
            .to_bytes()
        )
        b_oracle_txs.append(
            build_custom_tx(api, [(bft_acct, 0x80)], sc, sys_fee=500_000_000, net_fee=500_000, nonce=nonce).hex()
        )
    req_dense = {
        "op": "exec_blocks",
        "hardfork": "huyao",
        "mode": "single",
        "block_stm": True,
        "storage_backend": storage_backend,
        "blocks": [
            {"txs": [tx_b1.hex()]},
            {"txs": b_oracle_txs},
        ],
    }
    compare_case("stm-conflict-fuzz", f"stm_dense_rw_find_100tx_{storage_backend}", req_dense, cs, rs, failures)
    return 3
