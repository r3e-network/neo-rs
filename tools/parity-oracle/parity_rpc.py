"""JSON-RPC differential suite: C# Neo v3.11.3 RpcServer vs neo-rs neo-rpc-server."""

from __future__ import annotations

import base64
import hashlib
import json
import struct
from typing import Any

from parity_extended import bft_and_committee_accounts, build_custom_tx, build_nef3_with_tokens

_B58_ALPHABET = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"


def base58_check_encode(version: int, hash160_le: bytes) -> str:
    data = bytes([version]) + hash160_le
    chk = hashlib.sha256(hashlib.sha256(data).digest()).digest()[:4]
    payload = data + chk
    n = int.from_bytes(payload, "big")
    out: list[str] = []
    while n > 0:
        n, rem = divmod(n, 58)
        out.append(_B58_ALPHABET[rem])
    for b in payload:
        if b == 0:
            out.append("1")
        else:
            break
    return "".join(reversed(out))


def uint160_str(le_bytes: bytes) -> str:
    return "0x" + le_bytes[::-1].hex()


def uint256_str(le_bytes: bytes) -> str:
    return "0x" + le_bytes[::-1].hex()


def _sign_single_sig_tx(
    api: dict[str, Any],
    priv: int,
    signers: list[tuple[bytes, int]],
    script: bytes,
    sys_fee: int,
    net_fee: int,
    valid_until: int,
    nonce: int,
) -> bytes:
    sb_cls = api["ScriptBuilder"]
    pub = api["p256_pubkey_compressed"](priv)
    ver = sb_cls().push_bytes(pub).syscall("System.Crypto.CheckSig").to_bytes()
    unsigned = (
        bytearray([0])
        + struct.pack("<IqqI", nonce, sys_fee, net_fee, valid_until)
        + api["write_var_int"](len(signers))
    )
    for acct, scope in signers:
        unsigned.extend(acct)
        unsigned.append(scope)
    unsigned.extend(api["write_var_int"](0))  # attributes
    unsigned.extend(api["write_var_bytes"](script))
    tx_hash = hashlib.sha256(hashlib.sha256(bytes(unsigned)).digest()).digest()
    msg = struct.pack("<I", api["NETWORK_MAINNET"]) + tx_hash
    sig = api["p256_sign_deterministic"](priv, msg)
    inv = sb_cls().push_bytes(sig).to_bytes()
    return bytes(
        unsigned
        + api["write_var_int"](1)
        + api["write_var_bytes"](inv)
        + api["write_var_bytes"](ver)
    )


def _normalize_rpc_response(resp: Any, normalize_error_text: bool = False) -> Any:
    """Normalize only inherently random session/iterator UUIDs and optional fault/error text."""
    if not isinstance(resp, dict):
        return resp
    out = json.loads(json.dumps(resp))
    res = out.get("result")
    if isinstance(res, dict):
        if "session" in res and isinstance(res["session"], str) and len(res["session"]) >= 32:
            res["session"] = "<SESSION_UUID>"
        if res.get("state") == "FAULT" and isinstance(res.get("exception"), str) and res["exception"]:
            res["exception"] = "<FAULT_MSG>"
        stack = res.get("stack")
        if isinstance(stack, list):
            for item in stack:
                if isinstance(item, dict) and item.get("type") == "InteropInterface":
                    val = item.get("value")
                    if isinstance(val, dict) and "id" in val and isinstance(val["id"], str) and len(val["id"]) >= 32:
                        val["id"] = "<ITERATOR_UUID>"
                    if "id" in item and isinstance(item["id"], str) and len(item["id"]) >= 32:
                        item["id"] = "<ITERATOR_UUID>"
    err = out.get("error")
    if isinstance(err, dict) and normalize_error_text:
        # Narrow normalization: only C# reflection ArgumentException (-2147024809 -> -32602)
        # and generic JSON-RPC invalid-params (-32602) wording. All Neo domain error codes
        # (-100..-600), -32601, and their `data` payloads are compared strictly.
        if err.get("code") in (-2147024809, -32602):
            err["code"] = -32602
            err["message"] = "<INVALID_PARAMS_MSG>"
            err.pop("data", None)
    return out


def suite_rpc(
    api: dict[str, Any],
    cs: Any,
    rs: Any,
    hashes: dict[str, bytes],
    failures: list[dict[str, Any]],
) -> int:
    sb_cls = api["ScriptBuilder"]
    hash160_fn = api["hash160"]
    call_all = api["CALL_ALL"]

    gas_le = hashes["GasToken"]
    neo_le = hashes["NeoToken"]
    cm_le = hashes["ContractManagement"]
    bft_acct, comm_acct = bft_and_committee_accounts(sb_cls, hash160_fn)

    acct1_priv = 4242
    acct1_pub = api["p256_pubkey_compressed"](acct1_priv)
    acct1_ver = sb_cls().push_bytes(acct1_pub).syscall("System.Crypto.CheckSig").to_bytes()
    acct1_le = hash160_fn(acct1_ver)
    acct1_addr = base58_check_encode(0x35, acct1_le)
    bft_addr = base58_check_encode(0x35, bft_acct)

    # Deploy a probe contract `RpcProbe` with:
    # - _deploy(data, update): puts k1=v1, k2=v2 in storage
    # - safeAdd(a, b) -> Integer (safe=true)
    # - writeKey(k, v) -> Void
    # - makeIter() -> InteropInterface (Storage.Find("k"))
    p_dep = (
        sb_cls()
        .op("INITSLOT", bytes([0, 2]))
        .syscall("System.Storage.GetContext")
        .op("DUP")
        .push_bytes(b"v1")
        .push_bytes(b"k1")
        .op("ROT")
        .syscall("System.Storage.Put")
        .push_bytes(b"v2")
        .push_bytes(b"k2")
        .op("ROT")
        .syscall("System.Storage.Put")
        .op("RET")
        .to_bytes()
    )
    off_safe_add = len(p_dep)
    p_safe_add = (
        sb_cls()
        .op("INITSLOT", bytes([0, 2]))
        .op("LDARG0")
        .op("LDARG1")
        .op("ADD")
        .op("RET")
        .to_bytes()
    )
    off_write_key = off_safe_add + len(p_safe_add)
    p_write_key = (
        sb_cls()
        .op("INITSLOT", bytes([0, 2]))
        .op("LDARG1")
        .op("LDARG0")
        .syscall("System.Storage.GetContext")
        .syscall("System.Storage.Put")
        .op("RET")
        .to_bytes()
    )
    off_make_iter = off_write_key + len(p_write_key)
    p_make_iter = (
        sb_cls()
        .push_int(0)  # FindOptions.None
        .push_bytes(b"k")
        .syscall("System.Storage.GetReadOnlyContext")
        .syscall("System.Storage.Find")
        .op("RET")
        .to_bytes()
    )
    probe_code = p_dep + p_safe_add + p_write_key + p_make_iter
    probe_nef = build_nef3_with_tokens(api, probe_code, [])
    probe_chk = int.from_bytes(probe_nef[-4:], "little")
    probe_le = hash160_fn(sb_cls().op("ABORT").push_bytes(bft_acct).push_int(probe_chk).push_str("RpcProbe").to_bytes())
    probe_hash = uint160_str(probe_le)
    probe_manifest = json.dumps({
        "name": "RpcProbe",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [
                {"name": "_deploy", "parameters": [{"name": "data", "type": "Any"}, {"name": "update", "type": "Boolean"}], "returntype": "Void", "offset": 0, "safe": False},
                {"name": "safeAdd", "parameters": [{"name": "a", "type": "Integer"}, {"name": "b", "type": "Integer"}], "returntype": "Integer", "offset": off_safe_add, "safe": True},
                {"name": "writeKey", "parameters": [{"name": "k", "type": "ByteArray"}, {"name": "v", "type": "ByteArray"}], "returntype": "Void", "offset": off_write_key, "safe": False},
                {"name": "makeIter", "parameters": [], "returntype": "InteropInterface", "offset": off_make_iter, "safe": False},
            ],
            "events": [],
        },
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": [],
        "extra": None,
    }, separators=(",", ":"))

    # Block 1: fund acct1 with GAS & NEO, pay registerCandidate fee, deploy RpcProbe, register acct1 candidate & vote.
    b1_script = (
        sb_cls()
        .call_contract(gas_le, "transfer", call_all, [
            lambda s: s.push_bytes(bft_acct),
            lambda s: s.push_bytes(acct1_le),
            lambda s: s.push_int(200_000_000_000),
            lambda s: s.op("PUSHNULL"),
        ])
        .op("ASSERT")
        .call_contract(neo_le, "transfer", call_all, [
            lambda s: s.push_bytes(bft_acct),
            lambda s: s.push_bytes(acct1_le),
            lambda s: s.push_int(1_000_000),
            lambda s: s.op("PUSHNULL"),
        ])
        .op("ASSERT")
        .call_contract(cm_le, "deploy", call_all, [
            lambda s: s.push_bytes(probe_nef),
            lambda s: s.push_str(probe_manifest),
        ])
        .op("DROP")
        .op("RET")
        .to_bytes()
    )
    tx_b1_bytes = build_custom_tx(api, [(bft_acct, 0x80), (comm_acct, 0x80)], b1_script, sys_fee=5_000_000_000, net_fee=500_000, nonce=1101)
    tx_b1_hash_le = hashlib.sha256(hashlib.sha256(tx_b1_bytes[:-7]).digest()).digest()
    tx_b1_hash = uint256_str(tx_b1_hash_le)

    b2_script = (
        sb_cls()
        .call_contract(probe_le, "writeKey", call_all, [lambda s: s.push_bytes(b"k3"), lambda s: s.push_bytes(b"v3")])
        .op("DROP")
        .call_contract(neo_le, "registerCandidate", call_all, [lambda s: s.push_bytes(acct1_pub)])
        .op("ASSERT")
        .call_contract(neo_le, "vote", call_all, [lambda s: s.push_bytes(acct1_le), lambda s: s.push_bytes(acct1_pub)])
        .op("ASSERT")
        .op("RET")
        .to_bytes()
    )
    tx_b2_ok = _sign_single_sig_tx(api, acct1_priv, [(acct1_le, 0x01)], b2_script, 110_000_000_000, 1_500_000, 100, 1102)
    tx_b2_ok_hash_le = hashlib.sha256(hashlib.sha256(tx_b2_ok[:-109]).digest()).digest()
    tx_b2_ok_hash = uint256_str(tx_b2_ok_hash_le)

    tx_b2_fault = _sign_single_sig_tx(api, acct1_priv, [(acct1_le, 0x01)], bytes([api["OP"]["ABORT"]]), 50_000_000, 1_500_000, 100, 1103)
    tx_b2_fault_hash_le = hashlib.sha256(hashlib.sha256(tx_b2_fault[:-109]).digest()).digest()
    tx_b2_fault_hash = uint256_str(tx_b2_fault_hash_le)

    blocks_spec = [
        {"timestamp": 1_700_000_015_000, "txs": [tx_b1_bytes.hex()]},
        {"timestamp": 1_700_000_030_000, "txs": [tx_b2_ok.hex(), tx_b2_fault.hex()]},
    ]

    hash_probe = cs.call({
        "op": "rpc_batch",
        "hardfork": "huyao",
        "blocks": blocks_spec,
        "calls": [
            {"method": "getblockhash", "params": [0]},
            {"method": "getblockhash", "params": [1]},
            {"method": "getblockhash", "params": [2]},
        ],
    })
    b0_hash = hash_probe["responses"][0]["result"]
    b1_hash = hash_probe["responses"][1]["result"]
    b2_hash = hash_probe["responses"][2]["result"]

    gas_hash = uint160_str(gas_le)
    missing_hash256 = "0x" + ("ff" * 32)
    missing_hash160 = "0x" + ("ee" * 20)

    all_types_sb = (
        sb_cls()
        .op("PUSHNULL")
        .op("PUSHT")
        .push_int(-12345678901234567890)
        .push_bytes(b"\x01\x02\xab\xcd")
        .push_int(3).op("NEWBUFFER")
        .push_int(1).push_int(2).op("PUSH2").op("PACK")
        .push_int(3).push_int(4).op("PUSH2").op("PACKSTRUCT")
        .op("NEWMAP")
        .op("DUP").push_str("a").push_int(7).op("SETITEM")
        .op("PUSHA", struct.pack("<i", 0))
        .push_str("hi").op("PUSH1").op("PACK").push_str("RpcEvt").syscall("System.Runtime.Notify")
        .op("RET")
    )
    fault_script = sb_cls().push_str("rpc-boom").op("ABORTMSG").to_bytes()
    iter_script = (
        sb_cls()
        .call_contract(probe_le, "makeIter", call_all, [])
        .op("RET")
        .to_bytes()
    )
    diag_write_script = (
        sb_cls()
        .call_contract(probe_le, "writeKey", call_all, [lambda s: s.push_bytes(b"kd"), lambda s: s.push_bytes(b"vd")])
        .op("RET")
        .to_bytes()
    )

    # (case_name, method, params, mode: "exact" | "err_norm")
    rpc_cases: list[tuple[str, str, list[Any], str]] = [
        # --- Utilities ---
        ("validateaddress_valid", "validateaddress", [acct1_addr], "exact"),
        ("validateaddress_bft", "validateaddress", [bft_addr], "exact"),
        ("validateaddress_bad_ver", "validateaddress", [base58_check_encode(0x17, acct1_le)], "exact"),
        ("validateaddress_bad_chk", "validateaddress", [acct1_addr[:-1] + ("1" if acct1_addr[-1] != "1" else "2")], "exact"),
        ("validateaddress_garbage", "validateaddress", ["not-an-address"], "exact"),
        ("validateaddress_empty", "validateaddress", [""], "exact"),
        # --- Node ---
        ("getconnectioncount", "getconnectioncount", [], "exact"),
        ("getpeers", "getpeers", [], "exact"),
        # --- Blockchain ---
        ("getblockcount", "getblockcount", [], "exact"),
        ("getblockheadercount", "getblockheadercount", [], "exact"),
        ("getbestblockhash", "getbestblockhash", [], "exact"),
        ("getblockhash_0", "getblockhash", [0], "exact"),
        ("getblockhash_1", "getblockhash", [1], "exact"),
        ("getblockhash_2", "getblockhash", [2], "exact"),
        ("getblockhash_oob", "getblockhash", [999], "exact"),
        ("getblockhash_neg", "getblockhash", [-1], "err_norm"),
        ("getblockheader_0_raw", "getblockheader", [0, False], "exact"),
        ("getblockheader_0_json", "getblockheader", [0, True], "exact"),
        ("getblockheader_b0_hash", "getblockheader", [b0_hash, True], "exact"),
        ("getblockheader_b1_hash", "getblockheader", [b1_hash, True], "exact"),
        ("getblockheader_b2_json", "getblockheader", [2, 1], "exact"),
        ("getblockheader_missing", "getblockheader", [missing_hash256, True], "exact"),
        ("getblock_0_raw", "getblock", [0], "exact"),
        ("getblock_0_json", "getblock", [0, True], "exact"),
        ("getblock_1_raw", "getblock", [1, False], "exact"),
        ("getblock_1_json", "getblock", [1, True], "exact"),
        ("getblock_2_hash_json", "getblock", [b2_hash, True], "exact"),
        ("getblock_missing", "getblock", [missing_hash256, True], "exact"),
        ("getrawtransaction_b1_raw", "getrawtransaction", [tx_b1_hash], "exact"),
        ("getrawtransaction_b1_json", "getrawtransaction", [tx_b1_hash, True], "exact"),
        ("getrawtransaction_b2_ok_json", "getrawtransaction", [tx_b2_ok_hash, True], "exact"),
        ("getrawtransaction_b2_fault_json", "getrawtransaction", [tx_b2_fault_hash, True], "exact"),
        ("getrawtransaction_missing", "getrawtransaction", [missing_hash256, True], "exact"),
        ("gettransactionheight_b1", "gettransactionheight", [tx_b1_hash], "exact"),
        ("gettransactionheight_b2_ok", "gettransactionheight", [tx_b2_ok_hash], "exact"),
        ("gettransactionheight_b2_fault", "gettransactionheight", [tx_b2_fault_hash], "exact"),
        ("gettransactionheight_missing", "gettransactionheight", [missing_hash256], "exact"),
        ("getnativecontracts", "getnativecontracts", [], "exact"),
        ("getcontractstate_gas_hash", "getcontractstate", [gas_hash], "exact"),
        ("getcontractstate_gas_name", "getcontractstate", ["GasToken"], "exact"),
        ("getcontractstate_gas_id", "getcontractstate", [-6], "exact"),
        ("getcontractstate_probe_hash", "getcontractstate", [probe_hash], "exact"),
        ("getcontractstate_probe_id", "getcontractstate", [1], "exact"),
        ("getcontractstate_missing", "getcontractstate", [missing_hash160], "exact"),
        ("getstorage_probe_k1", "getstorage", [probe_hash, base64.b64encode(b"k1").decode("ascii")], "exact"),
        ("getstorage_probe_k3", "getstorage", [probe_hash, base64.b64encode(b"k3").decode("ascii")], "exact"),
        ("getstorage_missing_key", "getstorage", [probe_hash, base64.b64encode(b"zzz").decode("ascii")], "exact"),
        ("getstorage_missing_contract", "getstorage", [missing_hash160, base64.b64encode(b"k1").decode("ascii")], "exact"),
        ("findstorage_probe_k_none", "findstorage", [probe_hash, base64.b64encode(b"k").decode("ascii")], "exact"),
        ("findstorage_probe_k_empty_start", "findstorage", [probe_hash, base64.b64encode(b"k").decode("ascii"), ""], "exact"),
        ("findstorage_probe_k_after_k1", "findstorage", [probe_hash, base64.b64encode(b"k").decode("ascii"), base64.b64encode(b"k1").decode("ascii")], "exact"),
        ("findstorage_probe_k_after_k2", "findstorage", [probe_hash, base64.b64encode(b"k").decode("ascii"), base64.b64encode(b"k2").decode("ascii")], "exact"),
        ("findstorage_empty", "findstorage", [probe_hash, base64.b64encode(b"none").decode("ascii")], "exact"),
        ("findstorage_bad_start", "findstorage", [probe_hash, base64.b64encode(b"k").decode("ascii"), base64.b64encode(b"x").decode("ascii")], "err_norm"),
        ("getcommittee", "getcommittee", [], "exact"),
        ("getnextblockvalidators", "getnextblockvalidators", [], "exact"),
        ("getcandidates", "getcandidates", [], "exact"),
        ("getrawmempool_0", "getrawmempool", [False], "exact"),
        ("getrawmempool_1", "getrawmempool", [True], "exact"),
        # --- SmartContract ---
        ("invokescript_all_types_notify", "invokescript", [base64.b64encode(all_types_sb.to_bytes()).decode("ascii")], "exact"),
        ("invokescript_fault", "invokescript", [base64.b64encode(fault_script).decode("ascii")], "exact"),
        (
            "invokescript_with_signer",
            "invokescript",
            [
                base64.b64encode(sb_cls().push_bytes(acct1_le).syscall("System.Runtime.CheckWitness").op("RET").to_bytes()).decode("ascii"),
                [{"account": acct1_addr, "scopes": "CalledByEntry"}],
                False,
            ],
            "exact",
        ),
        (
            "invokescript_diagnostics_denied_default",
            "invokescript",
            [base64.b64encode(diag_write_script).decode("ascii"), [], True],
            "exact",
        ),
        ("invokefunction_gas_symbol", "invokefunction", [gas_hash, "symbol", []], "exact"),
        ("invokefunction_gas_decimals", "invokefunction", [gas_hash, "decimals", []], "exact"),
        ("invokefunction_gas_totalsupply", "invokefunction", [gas_hash, "totalSupply", []], "exact"),
        (
            "invokefunction_gas_balanceof",
            "invokefunction",
            [gas_hash, "balanceOf", [{"type": "Hash160", "value": uint160_str(acct1_le)}]],
            "exact",
        ),
        (
            "invokefunction_probe_safeadd",
            "invokefunction",
            [probe_hash, "safeAdd", [{"type": "Integer", "value": "19"}, {"type": "Integer", "value": "23"}]],
            "exact",
        ),
        (
            "invokefunction_stdlib_json_all_params",
            "invokefunction",
            [
                uint160_str(hashes["StdLib"]),
                "jsonSerialize",
                [{
                    "type": "Array",
                    "value": [
                        {"type": "Boolean", "value": True},
                        {"type": "Integer", "value": "42"},
                        {"type": "String", "value": "hi"},
                        {"type": "ByteArray", "value": base64.b64encode(b"neo").decode("ascii")},
                        {"type": "PublicKey", "value": acct1_pub.hex()},
                        {
                            "type": "Map",
                            "value": [
                                {"key": {"type": "String", "value": "k"}, "value": {"type": "Integer", "value": "9"}}
                            ],
                        },
                    ],
                }],
            ],
            "exact",
        ),
        ("invokefunction_missing_contract", "invokefunction", [missing_hash160, "symbol", []], "exact"),
        ("calculatenetworkfee_single", "calculatenetworkfee", [base64.b64encode(tx_b2_ok).decode("ascii")], "exact"),
        ("calculatenetworkfee_custom", "calculatenetworkfee", [base64.b64encode(tx_b1_bytes).decode("ascii")], "exact"),
        ("getunclaimedgas_bft", "getunclaimedgas", [bft_addr], "exact"),
        ("getunclaimedgas_acct1", "getunclaimedgas", [acct1_addr], "exact"),
        # --- Domain & JSON-RPC errors ---
        ("error_unknown_method", "nosuchmethod", [], "exact"),
        ("error_invalid_base64", "invokescript", ["%%%not-base64%%%"], "err_norm"),
        ("error_missing_param", "getblock", [], "err_norm"),
        ("error_bad_hash160_param", "invokefunction", [gas_hash, "balanceOf", [{"type": "Hash160", "value": acct1_addr}]], "err_norm"),
        # --- Removed in C# v3.11.3: both must return -32601 ---
        ("getblocksysfee_removed_v3113", "getblocksysfee", [1], "exact"),
    ]

    iter_call_idx = len(rpc_cases)
    rpc_cases.extend([
        ("invokescript_iter_session", "invokescript", [base64.b64encode(iter_script).decode("ascii")], "exact"),
        ("traverseiterator_page1", "traverseiterator", [f"$SESSION:{iter_call_idx}", f"$ITER:{iter_call_idx}", 2], "exact"),
        ("traverseiterator_page2", "traverseiterator", [f"$SESSION:{iter_call_idx}", f"$ITER:{iter_call_idx}", 10], "exact"),
        ("terminatesession_ok", "terminatesession", [f"$SESSION:{iter_call_idx}"], "exact"),
        ("traverseiterator_after_terminate", "traverseiterator", [f"$SESSION:{iter_call_idx}", f"$ITER:{iter_call_idx}", 2], "exact"),
    ])

    req = {
        "op": "rpc_batch",
        "hardfork": "huyao",
        "blocks": blocks_spec,
        "calls": [{"method": m, "params": p} for _, m, p, _ in rpc_cases],
    }

    cs_batch = cs.call(req)
    rs_batch = rs.call(req)
    if "harness_error" in cs_batch or "harness_error" in rs_batch:
        failures.append({
            "suite": "rpc",
            "name": "rpc_batch_setup",
            "diff": f"harness error: cs={cs_batch.get('harness_error')} rs={rs_batch.get('harness_error')}",
        })
        return 1

    cs_resps = cs_batch.get("responses", [])
    rs_resps = rs_batch.get("responses", [])
    for idx, (cname, method, params, mode) in enumerate(rpc_cases):
        raw_c = cs_resps[idx] if idx < len(cs_resps) else None
        raw_r = rs_resps[idx] if idx < len(rs_resps) else None
        c_val = _normalize_rpc_response(raw_c, normalize_error_text=(mode == "err_norm"))
        r_val = _normalize_rpc_response(raw_r, normalize_error_text=(mode == "err_norm"))
        diff = api["first_diff"](c_val, r_val)
        if diff is not None:
            failures.append({
                "suite": "rpc",
                "name": cname,
                "diff": diff,
                "method": method,
                "params": params,
                "csharp": raw_c,
                "rust": raw_r,
            })

    diag_cases = [
        (
            "invokescript_diagnostics_allowed",
            "invokescript",
            [base64.b64encode(diag_write_script).decode("ascii"), [], True],
            "exact",
        ),
        (
            "invokefunction_diagnostics_allowed",
            "invokefunction",
            [gas_hash, "symbol", [], [], True],
            "exact",
        ),
    ]
    diag_req = {
        "op": "rpc_batch",
        "hardfork": "huyao",
        "allow_diagnostic": True,
        "blocks": blocks_spec,
        "calls": [{"method": m, "params": p} for _, m, p, _ in diag_cases],
    }
    diag_cs = cs.call(diag_req)
    diag_rs = rs.call(diag_req)
    if "harness_error" in diag_cs or "harness_error" in diag_rs:
        failures.append({
            "suite": "rpc",
            "name": "rpc_batch_diag_setup",
            "diff": f"harness error: cs={diag_cs.get('harness_error')} rs={diag_rs.get('harness_error')}",
        })
        return len(rpc_cases) + 1
    d_cs_resps = diag_cs.get("responses", [])
    d_rs_resps = diag_rs.get("responses", [])
    for idx, (cname, method, params, mode) in enumerate(diag_cases):
        raw_c = d_cs_resps[idx] if idx < len(d_cs_resps) else None
        raw_r = d_rs_resps[idx] if idx < len(d_rs_resps) else None
        c_val = _normalize_rpc_response(raw_c, normalize_error_text=(mode == "err_norm"))
        r_val = _normalize_rpc_response(raw_r, normalize_error_text=(mode == "err_norm"))
        diff = api["first_diff"](c_val, r_val)
        if diff is not None:
            failures.append({
                "suite": "rpc",
                "name": cname,
                "diff": diff,
                "method": method,
                "params": params,
                "csharp": raw_c,
                "rust": raw_r,
            })

    return len(rpc_cases) + len(diag_cases)
