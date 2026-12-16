"""Contract lifecycle, CallFlags/permissions, multi-hop CheckWitness, onNEP17Payment, and contract/multisig verify differential."""

from __future__ import annotations

import base64
import hashlib
import json
import struct
from typing import Any

from parity_extended import bft_and_committee_accounts, build_custom_tx, build_nef3_with_tokens


def _build_signed_tx(
    api: dict[str, Any],
    priv_keys: list[int] | None,
    signers: list[tuple[bytes, int]],
    script: bytes,
    sys_fee: int = 100_000_000,
    net_fee: int = 500_000,
    valid_until: int = 100,
    nonce: int = 1,
    signer_extras: dict[int, bytes] | None = None,
    custom_witnesses: list[tuple[bytes, bytes]] | None = None,
) -> bytes:
    """Build a standard or custom-witness transaction with optional extra signer bytes (AllowedContracts/Groups/Rules)."""
    write_var_int = api["write_var_int"]
    write_var_bytes = api["write_var_bytes"]
    sb_cls = api["ScriptBuilder"]
    extras = signer_extras or {}

    unsigned = bytearray([0])
    unsigned.extend(struct.pack("<IqqI", nonce, sys_fee, net_fee, valid_until))
    unsigned.extend(write_var_int(len(signers)))
    for idx, (acct, scope) in enumerate(signers):
        unsigned.extend(acct)
        unsigned.append(scope)
        if idx in extras:
            unsigned.extend(extras[idx])
    unsigned.extend(write_var_int(0))  # attributes
    unsigned.extend(write_var_bytes(script))

    tx_hash = hashlib.sha256(hashlib.sha256(bytes(unsigned)).digest()).digest()
    msg = struct.pack("<I", api["NETWORK_MAINNET"]) + tx_hash

    out = bytearray(unsigned)
    if custom_witnesses is not None:
        out.extend(write_var_int(len(custom_witnesses)))
        for inv, ver in custom_witnesses:
            out.extend(write_var_bytes(inv))
            out.extend(write_var_bytes(ver))
    else:
        assert priv_keys is not None and len(priv_keys) == len(signers)
        out.extend(write_var_int(len(signers)))
        for priv in priv_keys:
            if priv == 0:
                out.extend(write_var_bytes(b""))
                out.extend(write_var_bytes(bytes([api["OP"]["PUSHT"]])))
            else:
                pub = api["p256_pubkey_compressed"](priv)
                ver = sb_cls().push_bytes(pub).syscall("System.Crypto.CheckSig").to_bytes()
                sig = api["p256_sign_deterministic"](priv, msg)
                inv = sb_cls().push_bytes(sig).to_bytes()
                out.extend(write_var_bytes(inv))
                out.extend(write_var_bytes(ver))
    return bytes(out)


def _signed_header_or_tx_digest(api: dict[str, Any], tx_bytes: bytes, n_witnesses: int) -> bytes:
    """Return signing message (network_magic || sha256(sha256(unsigned))) given raw unsigned len."""
    raise NotImplementedError


def _make_single_acct(api: dict[str, Any], priv: int) -> tuple[bytes, bytes]:
    sb_cls = api["ScriptBuilder"]
    pub = api["p256_pubkey_compressed"](priv)
    ver = sb_cls().push_bytes(pub).syscall("System.Crypto.CheckSig").to_bytes()
    return api["hash160"](ver), ver


def _make_multisig_acct(api: dict[str, Any], m: int, privs: list[int]) -> tuple[bytes, bytes, list[tuple[bytes, int]]]:
    sb_cls = api["ScriptBuilder"]
    pairs = sorted([(api["p256_pubkey_compressed"](p), p) for p in privs], key=lambda x: (x[0][1:], x[0][0]))
    sb = sb_cls().push_int(m)
    for pk, _ in pairs:
        sb.push_bytes(pk)
    sb.push_int(len(pairs)).syscall("System.Crypto.CheckMultisig")
    ver = sb.to_bytes()
    return api["hash160"](ver), ver, pairs


def _deploy_hash(api: dict[str, Any], sender_le: bytes, nef_bytes: bytes, name: str) -> bytes:
    checksum = int.from_bytes(nef_bytes[-4:], "little")
    script = (
        api["ScriptBuilder"]()
        .op("ABORT")
        .push_bytes(sender_le)
        .push_int(checksum)
        .push_str(name)
        .to_bytes()
    )
    return api["hash160"](script)


def _signed_group_entry(api: dict[str, Any], priv: int, contract_hash_le: bytes) -> dict[str, str]:
    pub = api["p256_pubkey_compressed"](priv)
    # ContractGroup.Signature signs the 20-byte contract UInt160 hash directly with SHA-256 + P-256 ECDSA.
    sig = api["p256_sign_deterministic"](priv, contract_hash_le)
    return {"pubkey": pub.hex(), "signature": base64.b64encode(sig).decode("ascii")}


def _encode_rule_bool(v: bool) -> bytes:
    return bytes([0x00, 1 if v else 0])


def _encode_rule_not(cond: bytes) -> bytes:
    return b"\x01" + cond


def _encode_rule_and(api: dict[str, Any], conds: list[bytes]) -> bytes:
    return b"\x02" + api["write_var_int"](len(conds)) + b"".join(conds)


def _encode_rule_or(api: dict[str, Any], conds: list[bytes]) -> bytes:
    return b"\x03" + api["write_var_int"](len(conds)) + b"".join(conds)


def _encode_rule_called_by_entry() -> bytes:
    return b"\x20"


def _encode_rule_script_hash(hash_le: bytes) -> bytes:
    return b"\x18" + hash_le


def _encode_rule_group(pub: bytes) -> bytes:
    return b"\x19" + pub


def _encode_rule_called_by_contract(hash_le: bytes) -> bytes:
    return b"\x28" + hash_le


def _encode_rule_called_by_group(pub: bytes) -> bytes:
    return b"\x29" + pub


def suite_contract_lifecycle(
    api: dict[str, Any],
    cs: Any,
    rs: Any,
    hashes: dict[str, bytes],
    failures: list[dict[str, Any]],
) -> int:
    sb_cls = api["ScriptBuilder"]
    call_all = api["CALL_ALL"]
    compare_case = api["compare_case"]
    hash160_fn = api["hash160"]
    bft_acct, comm_acct = bft_and_committee_accounts(sb_cls, hash160_fn)

    gas_le = hashes["GasToken"]
    cm_le = hashes["ContractManagement"]
    ledger_le = hashes["LedgerContract"]

    count = 0

    def check(name: str, req: dict[str, Any], exp_states: list[list[str]] | None = None) -> None:
        nonlocal count
        compare_case("contract-lifecycle", name, req, cs, rs, failures, expected_tx_states=exp_states)
        count += 1

    def check_raw(name: str, req: dict[str, Any]) -> None:
        nonlocal count
        compare_case("contract-lifecycle", name, req, cs, rs, failures)
        count += 1

    # ------------------------------------------------------------------
    # 1. Deploy / Update / Destroy & _deploy(data, update) rollback semantics
    # ------------------------------------------------------------------
    # Lifecycle contract v1:
    # - _deploy(data, update): if data == "fail" -> ABORT; else stores "ver"="v1" and "upd"=(update?1:0)
    # - putKeep(k, v): stores k->v
    # - doUpdate(nef, man, data): calls ContractManagement.update(nef, man, data)
    # - doDestroy(): calls ContractManagement.destroy()
    p_dep_v1 = (
        sb_cls()
        .op("INITSLOT", bytes([0, 2]))
        .op("LDARG0").push_str("fail").op("EQUAL").op("JMPIFNOT", bytes([3])).op("ABORT")
        .push_str("v1").push_str("ver").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .op("LDARG1").push_str("upd").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .op("RET")
        .to_bytes()
    )
    off_put = len(p_dep_v1)
    p_put = (
        sb_cls()
        .op("INITSLOT", bytes([0, 2]))
        .op("LDARG1").op("LDARG0").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .op("RET")
        .to_bytes()
    )
    off_upd = off_put + len(p_put)
    p_upd = (
        sb_cls()
        .op("INITSLOT", bytes([0, 3]))
        .call_contract(cm_le, "update", call_all, [lambda s: s.op("LDARG0"), lambda s: s.op("LDARG1"), lambda s: s.op("LDARG2")])
        .op("DROP")
        .op("RET")
        .to_bytes()
    )
    off_del = off_upd + len(p_upd)
    p_del = sb_cls().call_contract(cm_le, "destroy", call_all, []).op("DROP").op("RET").to_bytes()

    code_lc_v1 = p_dep_v1 + p_put + p_upd + p_del
    api.get("record_script", lambda _h: None)(code_lc_v1.hex())
    nef_lc_v1 = build_nef3_with_tokens(api, code_lc_v1, [])
    manifest_lc_v1 = json.dumps({
        "name": "LifecycleProbe",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [
                {"name": "_deploy", "parameters": [{"name": "data", "type": "Any"}, {"name": "update", "type": "Boolean"}], "returntype": "Void", "offset": 0, "safe": False},
                {"name": "putKeep", "parameters": [{"name": "k", "type": "String"}, {"name": "v", "type": "String"}], "returntype": "Void", "offset": off_put, "safe": False},
                {"name": "doUpdate", "parameters": [{"name": "nef", "type": "ByteArray"}, {"name": "man", "type": "String"}, {"name": "data", "type": "Any"}], "returntype": "Void", "offset": off_upd, "safe": False},
                {"name": "doDestroy", "parameters": [], "returntype": "Void", "offset": off_del, "safe": False},
            ],
            "events": [],
        },
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": [],
        "extra": None,
    }, separators=(",", ":"))
    lc_hash = _deploy_hash(api, bft_acct, nef_lc_v1, "LifecycleProbe")

    # v2 only writes "ver"="v2", "upd2"=update (faulting when data=="fail")
    p_dep_v2 = (
        sb_cls()
        .op("INITSLOT", bytes([0, 2]))
        .op("LDARG0").push_str("fail").op("EQUAL").op("JMPIFNOT", bytes([3])).op("ABORT")
        .push_str("v2").push_str("ver").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .op("LDARG1").push_str("upd2").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .op("RET")
        .to_bytes()
    )
    off_getv2 = len(p_dep_v2)
    p_getv2 = sb_cls().push_str("keep").syscall("System.Storage.GetReadOnlyContext").syscall("System.Storage.Get").op("RET").to_bytes()
    code_lc_v2 = p_dep_v2 + p_getv2
    api.get("record_script", lambda _h: None)(code_lc_v2.hex())
    nef_lc_v2 = build_nef3_with_tokens(api, code_lc_v2, [])
    manifest_lc_v2 = json.dumps({
        "name": "LifecycleProbe",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [
                {"name": "_deploy", "parameters": [{"name": "data", "type": "Any"}, {"name": "update", "type": "Boolean"}], "returntype": "Void", "offset": 0, "safe": False},
                {"name": "getKeep", "parameters": [], "returntype": "ByteArray", "offset": off_getv2, "safe": True},
            ],
            "events": [],
        },
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": [],
        "extra": None,
    }, separators=(",", ":"))

    # Tx1: deploy rollback (_deploy ABORTs on "fail") -> FAULT, contract absent
    sb_dep_fail = sb_cls().call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(nef_lc_v1), lambda s: s.push_str(manifest_lc_v1), lambda s: s.push_str("fail")]).op("DROP").op("RET")
    # Tx2: deploy success -> _deploy("ok", false) writes "ver"="v1", "upd"=0; plus putKeep("keep","val1")
    sb_dep_ok = (
        sb_cls()
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(nef_lc_v1), lambda s: s.push_str(manifest_lc_v1), lambda s: s.push_str("ok")]).op("DROP")
        .call_contract(lc_hash, "putKeep", call_all, [lambda s: s.push_str("keep"), lambda s: s.push_str("val1")]).op("DROP")
        .op("RET")
    )
    # Block 2 Tx1: update rollback (_deploy ABORTs on "fail") -> FAULT, contract remains v1
    sb_upd_fail = sb_cls().call_contract(lc_hash, "doUpdate", call_all, [lambda s: s.push_bytes(nef_lc_v2), lambda s: s.push_str(manifest_lc_v2), lambda s: s.push_str("fail")]).op("DROP").op("RET")
    # Block 2 Tx2: update success -> _deploy("ok", true) writes "ver"="v2", "upd2"=1, retains "keep"
    sb_upd_ok = sb_cls().call_contract(lc_hash, "doUpdate", call_all, [lambda s: s.push_bytes(nef_lc_v2), lambda s: s.push_str(manifest_lc_v2), lambda s: s.push_str("ok")]).op("DROP").op("RET")
    # Block 3 Tx1: call v2.getKeep() == "val1", Block 4: redeploy v1 (new id) after destroy -> wait v2 has no doDestroy, so test destroy in separate tx!
    sb_read_v2 = sb_cls().call_contract(lc_hash, "getKeep", call_all, []).push_str("val1").op("EQUAL").op("ASSERT").op("RET")

    check(
        "lc_deploy_fail_deploy_ok_update_fail_update_ok",
        {
            "op": "exec_blocks",
            "hardfork": "huyao",
            "mode": "single",
            "blocks": [
                {"txs": [
                    build_custom_tx(api, [(bft_acct, 0x01)], sb_dep_fail.to_bytes(), sys_fee=1_500_000_000, nonce=1001).hex(),
                    build_custom_tx(api, [(bft_acct, 0x01)], sb_dep_ok.to_bytes(), sys_fee=1_500_000_000, nonce=1002).hex(),
                ]},
                {"txs": [
                    build_custom_tx(api, [(bft_acct, 0x01)], sb_upd_fail.to_bytes(), sys_fee=1_500_000_000, nonce=1003).hex(),
                    build_custom_tx(api, [(bft_acct, 0x01)], sb_upd_ok.to_bytes(), sys_fee=1_500_000_000, nonce=1004).hex(),
                ]},
                {"txs": [
                    build_custom_tx(api, [(bft_acct, 0x01)], sb_read_v2.to_bytes(), sys_fee=100_000_000, nonce=1005).hex(),
                ]},
            ],
        },
        [["FAULT", "HALT"], ["FAULT", "HALT"], ["HALT"]],
    )

    # Destroy and re-deploy same contract from same sender in block 2 -> new contract id, storage cleared!
    sb_dep_des = (
        sb_cls()
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(nef_lc_v1), lambda s: s.push_str(manifest_lc_v1), lambda s: s.push_str("ok")]).op("DROP")
        .call_contract(lc_hash, "putKeep", call_all, [lambda s: s.push_str("keep"), lambda s: s.push_str("stale")]).op("DROP")
        .call_contract(lc_hash, "doDestroy", call_all, []).op("DROP")
        .op("RET")
    )
    sb_call_after_destroy = sb_cls().call_contract(lc_hash, "putKeep", call_all, [lambda s: s.push_str("a"), lambda s: s.push_str("b")]).op("DROP").op("RET")
    # Destroy blocks the destroyed contract hash on PolicyContract so re-deploying the exact same hash FAULTs,
    # while deploying v2/new NEF after destroy succeeds with next contract ID!
    sb_redeploy_same = sb_cls().call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(nef_lc_v1), lambda s: s.push_str(manifest_lc_v1), lambda s: s.push_str("re")]).op("DROP").op("RET")
    sb_redeploy_new = sb_cls().call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(nef_lc_v2), lambda s: s.push_str(manifest_lc_v2), lambda s: s.push_str("re")]).op("DROP").op("RET")
    check(
        "lc_destroy_fault_on_call_and_redeploy",
        {
            "op": "exec_blocks",
            "hardfork": "huyao",
            "mode": "single",
            "blocks": [
                {"txs": [build_custom_tx(api, [(bft_acct, 0x01)], sb_dep_des.to_bytes(), sys_fee=2_000_000_000, nonce=1010).hex()]},
                {"txs": [
                    build_custom_tx(api, [(bft_acct, 0x01)], sb_call_after_destroy.to_bytes(), sys_fee=200_000_000, nonce=1011).hex(),
                    build_custom_tx(api, [(bft_acct, 0x01)], sb_redeploy_same.to_bytes(), sys_fee=1_500_000_000, nonce=1012).hex(),
                    build_custom_tx(api, [(bft_acct, 0x01)], sb_redeploy_new.to_bytes(), sys_fee=1_500_000_000, nonce=1013).hex(),
                ]},
            ],
        },
        [["HALT"], ["FAULT", "FAULT", "HALT"]],
    )

    # NEF / manifest validation edge cases (deploy via exec_script -> all FAULT identically with identical exception/gas)
    bad_magic = bytearray(nef_lc_v1)
    bad_magic[0:4] = b"NEF2"
    bad_checksum = bytearray(nef_lc_v1)
    bad_checksum[-1] ^= 0xFF
    bad_tok_flags = build_nef3_with_tokens(api, bytes([api["OP"]["RET"]]), tokens=[(gas_le, "transfer", 4, True, 0xFF)])
    empty_script_nef = build_nef3_with_tokens(api, b"", [])
    bad_manifest_reserved = json.dumps({
        "name": "BadReserved", "groups": [], "features": {}, "supportedstandards": [],
        "abi": {"methods": [{"name": "_bad", "parameters": [], "returntype": "Void", "offset": 0, "safe": False}], "events": []},
        "permissions": [], "trusts": [], "extra": None,
    })
    bad_manifest_dup = json.dumps({
        "name": "BadDup", "groups": [], "features": {}, "supportedstandards": [],
        "abi": {"methods": [
            {"name": "m", "parameters": [], "returntype": "Void", "offset": 0, "safe": False},
            {"name": "m", "parameters": [], "returntype": "Void", "offset": 0, "safe": False},
        ], "events": []},
        "permissions": [], "trusts": [], "extra": None,
    })
    bad_manifest_empty_name = json.dumps({
        "name": "", "groups": [], "features": {}, "supportedstandards": [],
        "abi": {"methods": [{"name": "m", "parameters": [], "returntype": "Void", "offset": 0, "safe": False}], "events": []},
        "permissions": [], "trusts": [], "extra": None,
    })
    for tag, nef_b, man_s in [
        ("bad_magic", bytes(bad_magic), manifest_lc_v1),
        ("bad_checksum", bytes(bad_checksum), manifest_lc_v1),
        ("bad_token_call_flags", bad_tok_flags, manifest_lc_v1),
        ("empty_script", empty_script_nef, manifest_lc_v1),
        ("reserved_method_name", build_nef3_with_tokens(api, bytes([api["OP"]["RET"]])), bad_manifest_reserved),
        ("duplicate_method", build_nef3_with_tokens(api, bytes([api["OP"]["RET"]])), bad_manifest_dup),
        ("empty_manifest_name", build_nef3_with_tokens(api, bytes([api["OP"]["RET"]])), bad_manifest_empty_name),
    ]:
        sb = sb_cls().call_contract(cm_le, "deploy", call_all, [lambda s, n=nef_b: s.push_bytes(n), lambda s, m=man_s: s.push_str(m)]).op("RET")
        check_raw(f"lc_invalid_deploy_{tag}", {"op": "exec_script", "hardfork": "huyao", "script_hex": sb.to_hex()})

    # ------------------------------------------------------------------
    # 2. Cross-Contract CallFlags, Manifest Permissions & Groups,
    #    Multi-Hop CheckWitness (Entry -> A -> B), and onNEP17Payment
    # ------------------------------------------------------------------
    group_priv = 7707
    group_pub = api["p256_pubkey_compressed"](group_priv)

    # Callee B:
    # - _deploy: stores "s"="init"
    # - readState(): storage.get("s")
    # - writeState(v): storage.put("s", v); ret "w"
    # - emitNotify(tag): Runtime.Notify("Evt", [tag]); ret "n"
    # - checkWitness(acct): Runtime.CheckWitness(acct)
    # - selfRead(): System.Contract.Call(Runtime.GetExecutingScriptHash, "readState", ReadStates, [])
    # - onNEP17Payment(from, amt, data): if amt==777 -> ABORT; stores "nep17"=amt
    b_dep = sb_cls().op("INITSLOT", bytes([0, 2])).push_str("init").push_str("s").syscall("System.Storage.GetContext").syscall("System.Storage.Put").op("RET").to_bytes()
    b_off_read = len(b_dep)
    b_read = sb_cls().push_str("s").syscall("System.Storage.GetReadOnlyContext").syscall("System.Storage.Get").op("RET").to_bytes()
    b_off_write = b_off_read + len(b_read)
    b_write = sb_cls().op("INITSLOT", bytes([0, 1])).op("LDARG0").push_str("s").syscall("System.Storage.GetContext").syscall("System.Storage.Put").push_str("w").op("RET").to_bytes()
    b_off_notify = b_off_write + len(b_write)
    b_notify = sb_cls().op("INITSLOT", bytes([0, 1])).op("LDARG0").op("PUSH1").op("PACK").push_str("Evt").syscall("System.Runtime.Notify").push_str("n").op("RET").to_bytes()
    b_off_cw = b_off_notify + len(b_notify)
    b_cw = sb_cls().op("INITSLOT", bytes([0, 1])).op("LDARG0").syscall("System.Runtime.CheckWitness").op("RET").to_bytes()
    b_off_pay = b_off_cw + len(b_cw)
    b_pay = (
        sb_cls()
        .op("INITSLOT", bytes([0, 3]))
        .op("LDARG1").push_int(777).op("NUMEQUAL").op("JMPIFNOT", bytes([3])).op("ABORT")
        .op("LDARG1").push_str("nep17").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .op("RET")
        .to_bytes()
    )
    b_code = b_dep + b_read + b_write + b_notify + b_cw + b_pay
    api.get("record_script", lambda _h: None)(b_code.hex())
    b_nef = build_nef3_with_tokens(api, b_code, [])
    b_hash = _deploy_hash(api, bft_acct, b_nef, "CalleeB")
    b_group = _signed_group_entry(api, group_priv, b_hash)
    b_manifest = json.dumps({
        "name": "CalleeB",
        "groups": [b_group],
        "features": {},
        "supportedstandards": ["NEP-17"],
        "abi": {
            "methods": [
                {"name": "_deploy", "parameters": [{"name": "data", "type": "Any"}, {"name": "update", "type": "Boolean"}], "returntype": "Void", "offset": 0, "safe": False},
                {"name": "readState", "parameters": [], "returntype": "ByteArray", "offset": b_off_read, "safe": True},
                {"name": "writeState", "parameters": [{"name": "v", "type": "ByteArray"}], "returntype": "ByteArray", "offset": b_off_write, "safe": False},
                {"name": "emitNotify", "parameters": [{"name": "tag", "type": "Any"}], "returntype": "ByteArray", "offset": b_off_notify, "safe": False},
                {"name": "checkWitness", "parameters": [{"name": "acct", "type": "Hash160"}], "returntype": "Boolean", "offset": b_off_cw, "safe": True},
                {"name": "onNEP17Payment", "parameters": [{"name": "from", "type": "Hash160"}, {"name": "amount", "type": "Integer"}, {"name": "data", "type": "Any"}], "returntype": "Void", "offset": b_off_pay, "safe": False},
            ],
            "events": [{"name": "Evt", "parameters": [{"name": "tag", "type": "Any"}]}],
        },
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": [],
        "extra": None,
    }, separators=(",", ":"))

    # Contract NoPay C: safe readState + unsafe unsafePing, NO onNEP17Payment
    c_code = sb_cls().push_str("c_ok").op("RET").to_bytes()
    api.get("record_script", lambda _h: None)(c_code.hex())
    c_nef = build_nef3_with_tokens(api, c_code, [])
    c_hash = _deploy_hash(api, bft_acct, c_nef, "NoPayC")
    c_manifest = json.dumps({
        "name": "NoPayC",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [
                {"name": "readState", "parameters": [], "returntype": "ByteArray", "offset": 0, "safe": True},
                {"name": "unsafePing", "parameters": [], "returntype": "ByteArray", "offset": 0, "safe": False},
            ],
            "events": [],
        },
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": [],
        "extra": None,
    }, separators=(",", ":"))

    # Caller A (unrestricted "*" permission):
    # - forward(target, method, flags, args): System.Contract.Call(target, method, flags, args)
    # - nestedCheck(mid, leaf, flags1, flags2, acct): calls mid.forward(leaf, "checkWitness", flags2, [acct]) via flags1
    #   Also checks self witness in A first and packs [a_cw, b_cw] to test hop-1 AND hop-2!
    a_fwd = sb_cls().op("INITSLOT", bytes([0, 4])).op("LDARG3").op("LDARG2").op("LDARG1").op("LDARG0").syscall("System.Contract.Call").op("RET").to_bytes()
    a_off_nest = len(a_fwd)
    a_nest = (
        sb_cls()
        .op("INITSLOT", bytes([1, 5]))
        # loc0 = CheckWitness(LDARG4) in A (hop 1)
        .op("LDARG4").syscall("System.Runtime.CheckWitness").op("STLOC0")
        # pack [LDARG4] -> pack [LDARG1, "checkWitness", LDARG3, [LDARG4]] -> call LDARG0 ("forward", LDARG2)
        .op("LDARG4").op("PUSH1").op("PACK")  # args_for_B
        .op("LDARG3")                         # flags2
        .push_str("checkWitness")             # method_for_B
        .op("LDARG1")                         # leaf
        .op("PUSH4").op("PACK")               # args_for_mid_forward = [leaf, "checkWitness", flags2, [acct]]
        .op("LDARG2").push_str("forward").op("LDARG0").syscall("System.Contract.Call")
        # pack [loc0, res] -> wait PACK pops count then count items:
        .op("LDLOC0").op("SWAP").op("PUSH2").op("PACK")
        .op("RET")
        .to_bytes()
    )
    a_code = a_fwd + a_nest
    api.get("record_script", lambda _h: None)(a_code.hex())
    a_nef = build_nef3_with_tokens(api, a_code, [])
    a_hash = _deploy_hash(api, bft_acct, a_nef, "CallerA")
    a_manifest = json.dumps({
        "name": "CallerA",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [
                {"name": "forward", "parameters": [{"name": "target", "type": "Hash160"}, {"name": "method", "type": "String"}, {"name": "flags", "type": "Integer"}, {"name": "args", "type": "Array"}], "returntype": "Any", "offset": 0, "safe": False},
                {"name": "nestedCheck", "parameters": [{"name": "mid", "type": "Hash160"}, {"name": "leaf", "type": "Hash160"}, {"name": "flags1", "type": "Integer"}, {"name": "flags2", "type": "Integer"}, {"name": "acct", "type": "Hash160"}], "returntype": "Array", "offset": a_off_nest, "safe": False},
            ],
            "events": [],
        },
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": [],
        "extra": None,
    }, separators=(",", ":"))

    # RestrictedCaller R: same forward bytecode, ONLY permitted to call B.readState AND group_pub.writeState!
    r_nef = build_nef3_with_tokens(api, a_code, [])
    r_hash = _deploy_hash(api, bft_acct, r_nef, "RestrictedR")
    r_manifest = json.dumps({
        "name": "RestrictedR",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": json.loads(a_manifest)["abi"],
        "permissions": [
            {"contract": "0x" + b_hash[::-1].hex(), "methods": ["readState"]},
            {"contract": group_pub.hex(), "methods": ["writeState"]},
        ],
        "trusts": [],
        "extra": None,
    }, separators=(",", ":"))

    # Deploy B, C, A, R and fund user_acct in Block 1
    user_priv = 8801
    user_acct, user_ver = _make_single_acct(api, user_priv)
    sb_setup_contracts = (
        sb_cls()
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(user_acct), lambda s: s.push_int(50_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(b_nef), lambda s: s.push_str(b_manifest), lambda s: s.push_str("init")]).op("DROP")
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(c_nef), lambda s: s.push_str(c_manifest)]).op("DROP")
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(a_nef), lambda s: s.push_str(a_manifest)]).op("DROP")
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(r_nef), lambda s: s.push_str(r_manifest)]).op("DROP")
        .op("RET")
    )
    tx_setup = build_custom_tx(api, [(bft_acct, 0x01)], sb_setup_contracts.to_bytes(), sys_fee=6_000_000_000, net_fee=500_000, nonce=2000)

    # CallFlags & Permissions test block (Block 2):
    def tx_a_fwd(method: str, flags: int, args: list, nonce: int, caller: bytes = a_hash, target: bytes = b_hash) -> str:
        sb = (
            sb_cls()
            .call_contract(
                caller,
                "forward",
                call_all,
                [
                    lambda s, t=target: s.push_bytes(t),
                    lambda s, m=method: s.push_str(m),
                    lambda s, f=flags: s.push_int(f),
                    lambda s, a=args: s.pack_array(a),
                ],
            )
            .op("DROP")
            .op("RET")
        )
        return build_custom_tx(api, [(bft_acct, 0x01)], sb.to_bytes(), sys_fee=100_000_000, nonce=nonce).hex()

    block2_cf_txs = [
        tx_a_fwd("readState", 0x00, [], 2010),                              # CallFlags.None -> FAULT (missing ReadStates)
        tx_a_fwd("readState", 0x01, [], 2011),                              # CallFlags.ReadStates -> HALT
        tx_a_fwd("writeState", 0x05, [lambda s: s.push_str("v2")], 2012),   # ReadOnly (ReadStates|AllowCall) -> FAULT
        tx_a_fwd("writeState", 0x03, [lambda s: s.push_str("v2")], 2013),   # States (Read|Write) -> HALT
        tx_a_fwd("emitNotify", 0x03, [lambda s: s.push_str("hi")], 2014),   # States without AllowNotify -> FAULT
        tx_a_fwd("emitNotify", 0x0B, [lambda s: s.push_str("hi")], 2015),   # States|AllowNotify -> HALT
        # Nested call without AllowCall (caller=A calls A.forward(B, "readState", All, []) via CallFlags.States=0x03 -> FAULT!)
        sb_cls().call_contract(a_hash, "nestedCheck", call_all, [lambda s: s.push_bytes(a_hash), lambda s: s.push_bytes(b_hash), lambda s: s.push_int(0x03), lambda s: s.push_int(0x0F), lambda s: s.push_bytes(bft_acct)]).op("DROP").op("RET").to_bytes(),
    ]
    block2_cf_txs[-1] = build_custom_tx(api, [(bft_acct, 0x01)], block2_cf_txs[-1], sys_fee=100_000_000, nonce=2016).hex()  # type: ignore[arg-type]
    block2_cf_txs.extend([
        tx_a_fwd("readState", 0x0F, [], 2017, caller=r_hash, target=b_hash),                             # Manifest permission exact contract+method -> HALT
        tx_a_fwd("emitNotify", 0x0F, [lambda s: s.push_str("no")], 2018, caller=r_hash, target=b_hash),   # Manifest denies emitNotify -> FAULT
        tx_a_fwd("writeState", 0x0F, [lambda s: s.push_str("grp")], 2019, caller=r_hash, target=b_hash),  # Manifest permits via ContractGroup! -> HALT
        tx_a_fwd("readState", 0x0F, [], 2020, caller=r_hash, target=c_hash),                             # safe: true bypasses permission check -> HALT
        tx_a_fwd("unsafePing", 0x0F, [], 2021, caller=r_hash, target=c_hash),                            # safe: false & C not in R's permissions/group -> FAULT
    ])
    check(
        "cc_callflags_and_manifest_permissions",
        {
            "op": "exec_blocks",
            "hardfork": "huyao",
            "mode": "single",
            "blocks": [
                {"txs": [tx_setup.hex()]},
                {"txs": block2_cf_txs},
            ],
        },
        [["HALT"], ["FAULT", "HALT", "FAULT", "HALT", "FAULT", "HALT", "FAULT", "HALT", "FAULT", "HALT", "HALT", "FAULT"]],
    )

    # Multi-hop CheckWitness (Entry -> A -> A.forward -> B.checkWitness):
    # Entry = CheckWitness(user_acct) directly, then A.nestedCheck(A, B, All, All, user_acct) returns [hop1_in_A, hop2_in_B],
    # pack [entry_cw, hop1_in_A, hop2_in_B] and Assert it or store/notify it via CheckWitness result in storage!
    def cw_script() -> bytes:
        # Entry calls CheckWitness(user_acct) directly, calls A.nestedCheck -> [hop1_A, hop2_B],
        # then emits notification via CalleeB.emitNotify([entry_cw, [hop1_A, hop2_B]]) so exact
        # CheckWitness booleans are compared via notifications in both C# and Rust!
        return (
            sb_cls()
            .op("INITSLOT", bytes([1, 0]))
            .push_bytes(user_acct).syscall("System.Runtime.CheckWitness").op("STLOC0")
            .call_contract(a_hash, "nestedCheck", call_all, [lambda s: s.push_bytes(a_hash), lambda s: s.push_bytes(b_hash), lambda s: s.push_int(0x0F), lambda s: s.push_int(0x0F), lambda s: s.push_bytes(user_acct)])
            .op("LDLOC0")
            .op("SWAP").op("PUSH2").op("PACK")  # [entry, [hop1_A, hop2_B]]
            .op("PUSH1").op("PACK")             # arg list [arg]
            .push_int(call_all).push_str("emitNotify").push_bytes(b_hash).syscall("System.Contract.Call").op("DROP")
            .op("RET")
            .to_bytes()
        )

    cw_s = cw_script()
    cw_txs = [
        _build_signed_tx(api, [user_priv], [(user_acct, 0x00)], cw_s, nonce=2100),  # Scope None -> [T?, wait CheckWitness(signer) with None is Entry? NO None=[F,F,F]? We'll verify C#==Rust!]
        _build_signed_tx(api, [user_priv], [(user_acct, 0x01)], cw_s, nonce=2101),  # CalledByEntry -> [T, T, F]
        _build_signed_tx(api, [user_priv], [(user_acct, 0x80)], cw_s, nonce=2102),  # Global -> [T, T, T]
        _build_signed_tx(api, [user_priv], [(user_acct, 0x10)], cw_s, nonce=2103, signer_extras={0: api["write_var_int"](1) + a_hash}),  # CustomContracts=[A] -> [T, T, F]
        _build_signed_tx(api, [user_priv], [(user_acct, 0x10)], cw_s, nonce=2104, signer_extras={0: api["write_var_int"](1) + b_hash}),  # CustomContracts=[B] -> [T, F, T]
        _build_signed_tx(api, [user_priv], [(user_acct, 0x20)], cw_s, nonce=2105, signer_extras={0: api["write_var_int"](1) + group_pub}),  # CustomGroups=[group_pub] (B has group) -> [T, F, T]
        # WitnessRules: Allow CalledByContract(B) -> [T, F, T]
        _build_signed_tx(api, [user_priv], [(user_acct, 0x40)], cw_s, nonce=2106, signer_extras={0: api["write_var_int"](1) + b"\x01" + _encode_rule_called_by_contract(b_hash)}),
        # WitnessRules: [Deny CalledByContract(B), Allow CalledByEntry] -> [T, T, F]
        _build_signed_tx(api, [user_priv], [(user_acct, 0x40)], cw_s, nonce=2107, signer_extras={0: api["write_var_int"](2) + b"\x00" + _encode_rule_called_by_contract(b_hash) + b"\x01" + _encode_rule_called_by_entry()}),
        # WitnessRules: Allow And([CalledByContract(A), Not(CalledByGroup(group_pub))]) -> [T, T, F]
        _build_signed_tx(api, [user_priv], [(user_acct, 0x40)], cw_s, nonce=2108, signer_extras={0: api["write_var_int"](1) + b"\x01" + _encode_rule_and(api, [_encode_rule_called_by_contract(a_hash), _encode_rule_not(_encode_rule_called_by_group(group_pub))])}),
        # WitnessRules: Allow Or([ScriptHash(B), CalledByGroup(group_pub)]) -> [T, F, T]
        _build_signed_tx(api, [user_priv], [(user_acct, 0x40)], cw_s, nonce=2109, signer_extras={0: api["write_var_int"](1) + b"\x01" + _encode_rule_or(api, [_encode_rule_script_hash(b_hash), _encode_rule_called_by_group(group_pub)])}),
    ]
    check(
        "cc_multihop_checkwitness_scopes_and_rules",
        {
            "op": "exec_blocks",
            "hardfork": "huyao",
            "mode": "single",
            "blocks": [
                {"txs": [tx_setup.hex()]},
                {"txs": [t.hex() for t in cw_txs]},
            ],
        },
        [["HALT"], ["HALT"] * len(cw_txs)],
    )

    # NEP-17 onNEP17Payment callback semantics:
    pay_ok = sb_cls().call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(user_acct), lambda s: s.push_bytes(b_hash), lambda s: s.push_int(1_234_567), lambda s: s.push_str("memo")]).op("ASSERT").op("RET").to_bytes()
    pay_cb_fault = sb_cls().call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(user_acct), lambda s: s.push_bytes(b_hash), lambda s: s.push_int(777), lambda s: s.push_str("boom")]).op("ASSERT").op("RET").to_bytes()
    pay_no_method = sb_cls().call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(user_acct), lambda s: s.push_bytes(c_hash), lambda s: s.push_int(1000), lambda s: s.op("PUSHNULL")]).op("ASSERT").op("RET").to_bytes()
    pay_states_only = sb_cls().call_contract(gas_le, "transfer", 0x03, [lambda s: s.push_bytes(user_acct), lambda s: s.push_bytes(b_hash), lambda s: s.push_int(1000), lambda s: s.op("PUSHNULL")]).op("ASSERT").op("RET").to_bytes()
    check(
        "cc_nep17_on_payment_callbacks",
        {
            "op": "exec_blocks",
            "hardfork": "huyao",
            "mode": "single",
            "blocks": [
                {"txs": [tx_setup.hex()]},
                {"txs": [
                    _build_signed_tx(api, [user_priv], [(user_acct, 0x01)], pay_ok, nonce=2200).hex(),
                    _build_signed_tx(api, [user_priv], [(user_acct, 0x01)], pay_cb_fault, nonce=2201).hex(),
                    _build_signed_tx(api, [user_priv], [(user_acct, 0x01)], pay_no_method, nonce=2202).hex(),
                    _build_signed_tx(api, [user_priv], [(user_acct, 0x01)], pay_states_only, nonce=2203).hex(),
                ]},
            ],
        },
        [["HALT"], ["HALT", "FAULT", "FAULT", "FAULT"]],
    )

    # ------------------------------------------------------------------
    # 3. Multi-Sig (2-of-3) & Contract-Based verify() + CalculateNetworkFee
    # ------------------------------------------------------------------
    ms_privs = [8901, 8902, 8903]
    ms_acct, ms_ver, ms_pairs = _make_multisig_acct(api, 2, ms_privs)

    # Seed multisig tx
    ms_unsigned = (
        bytearray([0])
        + struct.pack("<IqqI", 2300, 0, 50_000_000, 100)
        + api["write_var_int"](1)
        + ms_acct + bytes([0x01])
        + api["write_var_int"](0)
        + api["write_var_bytes"](bytes([api["OP"]["RET"]]))
    )
    ms_msg = struct.pack("<I", api["NETWORK_MAINNET"]) + hashlib.sha256(hashlib.sha256(bytes(ms_unsigned)).digest()).digest()
    ms_sig0 = api["p256_sign_deterministic"](ms_pairs[0][1], ms_msg)
    ms_sig1 = api["p256_sign_deterministic"](ms_pairs[1][1], ms_msg)
    ms_sig2 = api["p256_sign_deterministic"](ms_pairs[2][1], ms_msg)

    tx_ms_ok = _build_signed_tx(
        api, None, [(ms_acct, 0x01)], bytes([api["OP"]["RET"]]), sys_fee=0, net_fee=50_000_000, nonce=2300,
        custom_witnesses=[(sb_cls().push_bytes(ms_sig0).push_bytes(ms_sig2).to_bytes(), ms_ver)],
    )
    tx_ms_bad_order = _build_signed_tx(
        api, None, [(ms_acct, 0x01)], bytes([api["OP"]["RET"]]), sys_fee=0, net_fee=50_000_000, nonce=2300,
        custom_witnesses=[(sb_cls().push_bytes(ms_sig2).push_bytes(ms_sig0).to_bytes(), ms_ver)],
    )
    tx_ms_too_few = _build_signed_tx(
        api, None, [(ms_acct, 0x01)], bytes([api["OP"]["RET"]]), sys_fee=0, net_fee=50_000_000, nonce=2300,
        custom_witnesses=[(sb_cls().push_bytes(ms_sig1).to_bytes(), ms_ver)],
    )
    for cname, txb in [("multisig_2of3_valid", tx_ms_ok), ("multisig_2of3_wrong_order", tx_ms_bad_order), ("multisig_2of3_insufficient", tx_ms_too_few)]:
        check_raw(cname, {
            "op": "verify_tx",
            "hardfork": "huyao",
            "block_index": 1,
            "tx_hex": txb.hex(),
            "gas_balances": [{"account": ms_acct.hex(), "amount": "5000000000"}],
        })

    # Contract-based verify(): VerifyArg (arg == 0xAA), VerifyFalse, VerifyFault
    v_arg_code = sb_cls().op("INITSLOT", bytes([0, 1])).op("LDARG0").push_bytes(b"\xAA").op("EQUAL").op("RET").to_bytes()
    v_false_code = sb_cls().op("PUSHF").op("RET").to_bytes()
    v_fault_code = sb_cls().op("ABORT").to_bytes()
    for _c in (v_arg_code, v_false_code, v_fault_code):
        api.get("record_script", lambda _h: None)(_c.hex())

    def make_v_contract(name: str, code: bytes, has_arg: bool) -> tuple[bytes, str, bytes]:
        nef = build_nef3_with_tokens(api, code, [])
        params = [{"name": "arg", "type": "ByteArray"}] if has_arg else []
        man = json.dumps({
            "name": name,
            "groups": [],
            "features": {},
            "supportedstandards": [],
            "abi": {"methods": [{"name": "verify", "parameters": params, "returntype": "Boolean", "offset": 0, "safe": True}], "events": []},
            "permissions": [],
            "trusts": [],
            "extra": None,
        }, separators=(",", ":"))
        return nef, man, _deploy_hash(api, bft_acct, nef, name)

    va_nef, va_man, va_hash = make_v_contract("VerifyArg", v_arg_code, True)
    vf_nef, vf_man, vf_hash = make_v_contract("VerifyFalse", v_false_code, False)
    vx_nef, vx_man, vx_hash = make_v_contract("VerifyFault", v_fault_code, False)

    sb_seed_verifiers = (
        sb_cls()
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(va_hash), lambda s: s.push_int(5_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(vf_hash), lambda s: s.push_int(5_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(vx_hash), lambda s: s.push_int(5_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(va_nef), lambda s: s.push_str(va_man)]).op("DROP")
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(vf_nef), lambda s: s.push_str(vf_man)]).op("DROP")
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(vx_nef), lambda s: s.push_str(vx_man)]).op("DROP")
        .op("RET")
    )
    tx_seed_v = build_custom_tx(api, [(bft_acct, 0x01)], sb_seed_verifiers.to_bytes(), sys_fee=4_000_000_000, net_fee=500_000, nonce=2400)
    seed_v_res = cs.call({
        "op": "exec_block",
        "hardfork": "huyao",
        "block_index": 1,
        "txs": [tx_seed_v.hex()],
    })
    assert seed_v_res.get("tx_results", [{}])[0].get("vm_state") == "HALT", f"seed verifier contracts failed: {seed_v_res}"
    # Extract ContractManagement (-1) & GasToken (-6) contract deployments/balances so verify_tx sees deployed contracts!
    v_pre_storage = [
        {"id": e["id"], "key_hex": e["key_hex"], "value_hex": e["value_hex"]}
        for e in seed_v_res.get("storage", [])
        if e.get("id") in (-1, -6)
    ]

    for cname, signer_h, inv_sb in [
        ("contract_verify_arg_true", va_hash, sb_cls().push_bytes(b"\xAA").to_bytes()),
        ("contract_verify_arg_false", va_hash, sb_cls().push_bytes(b"\xBB").to_bytes()),
        ("contract_verify_false", vf_hash, b""),
        ("contract_verify_fault", vx_hash, b""),
    ]:
        tx_cv = _build_signed_tx(
            api, None, [(signer_h, 0x00)], bytes([api["OP"]["RET"]]),
            sys_fee=0, net_fee=20_000_000, nonce=2410,
            custom_witnesses=[(inv_sb, b"")],
        )
        check_raw(cname, {
            "op": "verify_tx",
            "hardfork": "huyao",
            "block_index": 1,
            "tx_hex": tx_cv.hex(),
            "pre_storage": v_pre_storage,
        })

    # ContractManagement.setMinimumDeploymentFee / getMinimumDeploymentFee BigInteger parity:
    # Setting >= 2^63 HALTs and stores arbitrary BigInteger; subsequent GetMinimumDeploymentFee FAULTs on Int64 overflow.
    sb_set_big_fee = sb_cls().call_contract(
        cm_le,
        "setMinimumDeploymentFee",
        call_all,
        [lambda s: s.push_int(1 << 63)],
    ).op("DROP").op("RET")
    sb_get_big_fee = sb_cls().call_contract(cm_le, "getMinimumDeploymentFee", call_all, []).op("DROP").op("RET")
    check(
        "cm_min_deployment_fee_bigint_overflow",
        {
            "op": "exec_blocks",
            "hardfork": "huyao",
            "mode": "single",
            "blocks": [
                {"txs": [build_custom_tx(api, [(bft_acct, 0x80), (comm_acct, 0x80)], sb_set_big_fee.to_bytes(), sys_fee=100_000_000, nonce=2501).hex()]},
                {"txs": [build_custom_tx(api, [(bft_acct, 0x01)], sb_get_big_fee.to_bytes(), sys_fee=100_000_000, nonce=2502).hex()]},
            ],
        },
        [["HALT"], ["FAULT"]],
    )

    # ContractManagement.deploy / update trailing NEF bytes (C# nefFile.AsSerializable ignores trailing bytes).
    nef_lc_v1_trailing = nef_lc_v1 + b"\x99\x00"
    nef_lc_v2_trailing = nef_lc_v2 + b"\xAA\xBB"
    sb_dep_trailing = (
        sb_cls()
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(nef_lc_v1_trailing), lambda s: s.push_str(manifest_lc_v1), lambda s: s.push_str("ok")]).op("DROP")
        .call_contract(lc_hash, "putKeep", call_all, [lambda s: s.push_str("keep"), lambda s: s.push_str("val_t")]).op("DROP")
        .op("RET")
    )
    sb_upd_trailing = sb_cls().call_contract(lc_hash, "doUpdate", call_all, [lambda s: s.push_bytes(nef_lc_v2_trailing), lambda s: s.push_str(manifest_lc_v2), lambda s: s.push_str("ok")]).op("DROP").op("RET")
    sb_read_trailing = sb_cls().call_contract(lc_hash, "getKeep", call_all, []).push_str("val_t").op("EQUAL").op("ASSERT").op("RET")
    check(
        "cm_deploy_and_update_trailing_nef_bytes",
        {
            "op": "exec_blocks",
            "hardfork": "huyao",
            "mode": "single",
            "blocks": [
                {"txs": [build_custom_tx(api, [(bft_acct, 0x01)], sb_dep_trailing.to_bytes(), sys_fee=1_500_000_000, nonce=2510).hex()]},
                {"txs": [build_custom_tx(api, [(bft_acct, 0x01)], sb_upd_trailing.to_bytes(), sys_fee=1_500_000_000, nonce=2511).hex()]},
                {"txs": [build_custom_tx(api, [(bft_acct, 0x01)], sb_read_trailing.to_bytes(), sys_fee=100_000_000, nonce=2512).hex()]},
            ],
        },
        [["HALT"], ["HALT"], ["HALT"]],
    )

    # CheckWitness on a Transaction carrying an OracleResponse for a missing OracleRequest must FAULT (matching C# NullReferenceException).
    oracle_resp_attr = bytes([0x11]) + struct.pack("<QB", 999, 0) + api["write_var_bytes"](b"")
    oracle_cw_script = sb_cls().push_bytes(comm_acct).syscall("System.Runtime.CheckWitness").op("DROP").op("RET").to_bytes()
    write_var_int = api["write_var_int"]
    write_var_bytes = api["write_var_bytes"]
    tx_oracle_missing = (
        bytes([0])
        + struct.pack("<IqqI", 2520, 100_000_000, 500_000, 100)
        + write_var_int(1) + bft_acct + bytes([0x01])
        + write_var_int(1) + oracle_resp_attr
        + write_var_bytes(oracle_cw_script)
        + write_var_int(1) + write_var_bytes(b"") + write_var_bytes(bytes([api["OP"]["PUSHT"]]))
    )
    check(
        "cw_oracle_response_missing_request_faults",
        {
            "op": "exec_blocks",
            "hardfork": "huyao",
            "mode": "single",
            "blocks": [
                {"txs": [tx_oracle_missing.hex()]},
            ],
        },
        [["FAULT"]],
    )

    return count
