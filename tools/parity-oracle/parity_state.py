"""StateService MPT proof & historical state RPC differential (C# v3.11.6 vs neo-rs)."""

from __future__ import annotations

import base64
import json
from typing import Any

from parity_extended import bft_and_committee_accounts, build_custom_tx, build_nef3_with_tokens
from parity_rpc import _sign_single_sig_tx, uint160_str


def proof_values(
    calls: list[dict[str, Any]], responses: list[dict[str, Any]], index: int
) -> list[tuple[str, str, str | None]]:
    """Pair each proof with the value at the same root, contract and key."""
    call = calls[index]
    if index >= len(responses) or not isinstance(responses[index], dict):
        return []
    result = responses[index].get("result")
    if call.get("method") == "getproof" and isinstance(result, str):
        expected = next((
            resp.get("result") for other, resp in zip(calls, responses)
            if other.get("method") == "getstate" and other.get("params") == call.get("params")
        ), None)
        return [("getproof", result, expected)]
    proofs = []
    if call.get("method") == "findstates" and isinstance(result, dict):
        rows = result.get("results") or []
        for field, pos in (("firstProof", 0), ("lastProof", -1)):
            if isinstance(result.get(field), str):
                proofs.append((field, result[field], rows[pos].get("value") if rows else None))
    return proofs


def _canonicalize_proof_b64(proof_b64: str) -> dict[str, Any]:
    """Decode StateProof wire bytes `(key, count, nodes[])` so unordered HashSet node order doesn't mask real diffs."""
    raw = base64.b64decode(proof_b64)
    pos = 0

    def read_vi() -> int:
        nonlocal pos
        fb = raw[pos]
        pos += 1
        if fb == 0xFD:
            v = int.from_bytes(raw[pos : pos + 2], "little")
            pos += 2
            return v
        if fb == 0xFE:
            v = int.from_bytes(raw[pos : pos + 4], "little")
            pos += 4
            return v
        if fb == 0xFF:
            v = int.from_bytes(raw[pos : pos + 8], "little")
            pos += 8
            return v
        return fb

    def read_vb() -> bytes:
        nonlocal pos
        n = read_vi()
        chunk = raw[pos : pos + n]
        pos += n
        return chunk

    key_hex = read_vb().hex()
    cnt = read_vi()
    nodes = sorted(read_vb().hex() for _ in range(cnt))
    return {"key": key_hex, "nodes": nodes, "trailing": raw[pos:].hex()}


def suite_state_rpc(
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
    cm_le = hashes["ContractManagement"]
    bft_acct, comm_acct = bft_and_committee_accounts(sb_cls, hash160_fn)

    acct1_priv = 7777
    acct1_pub = api["p256_pubkey_compressed"](acct1_priv)
    acct1_ver = sb_cls().push_bytes(acct1_pub).syscall("System.Crypto.CheckSig").to_bytes()
    acct1_le = hash160_fn(acct1_ver)

    # Deploy `StateProbe`:
    # - _deploy: puts k1=v1, k2=v2, k3=v3, k4=v4, k5=v5
    # - mutate(): updates k2=v2_updated, deletes k3, puts k6=v6
    p_dep_sb = sb_cls().op("INITSLOT", bytes([0, 2])).syscall("System.Storage.GetContext")
    for k, v in [(b"k1", b"v1"), (b"k2", b"v2"), (b"k3", b"v3"), (b"k4", b"v4"), (b"k5", b"v5")]:
        p_dep_sb.op("DUP").push_bytes(v).push_bytes(k).op("ROT").syscall("System.Storage.Put")
    p_dep = p_dep_sb.op("DROP").op("RET").to_bytes()

    off_mutate = len(p_dep)
    p_mutate = (
        sb_cls()
        .syscall("System.Storage.GetContext")
        .op("DUP").push_bytes(b"v2_updated").push_bytes(b"k2").op("ROT").syscall("System.Storage.Put")
        .op("DUP").push_bytes(b"k3").op("SWAP").syscall("System.Storage.Delete")
        .op("DUP").push_bytes(b"v6").push_bytes(b"k6").op("ROT").syscall("System.Storage.Put")
        .op("DROP")
        .op("RET")
        .to_bytes()
    )
    probe_code = p_dep + p_mutate
    probe_nef = build_nef3_with_tokens(api, probe_code, [])
    probe_chk = int.from_bytes(probe_nef[-4:], "little")
    probe_le = hash160_fn(sb_cls().op("ABORT").push_bytes(bft_acct).push_int(probe_chk).push_str("StateProbe").to_bytes())
    probe_hash = uint160_str(probe_le)
    probe_manifest = json.dumps({
        "name": "StateProbe",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [
                {"name": "_deploy", "parameters": [{"name": "data", "type": "Any"}, {"name": "update", "type": "Boolean"}], "returntype": "Void", "offset": 0, "safe": False},
                {"name": "mutate", "parameters": [], "returntype": "Void", "offset": off_mutate, "safe": False},
            ],
            "events": [],
        },
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": [],
        "extra": None,
    }, separators=(",", ":"))

    b1_script = (
        sb_cls()
        .call_contract(gas_le, "transfer", call_all, [
            lambda s: s.push_bytes(bft_acct),
            lambda s: s.push_bytes(acct1_le),
            lambda s: s.push_int(50_000_000_000),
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
    tx1 = build_custom_tx(api, [(bft_acct, 0x80), (comm_acct, 0x80)], b1_script, sys_fee=5_000_000_000, net_fee=500_000, nonce=2101)

    b2_script = sb_cls().call_contract(probe_le, "mutate", call_all, []).op("DROP").op("RET").to_bytes()
    tx2 = _sign_single_sig_tx(api, acct1_priv, [(acct1_le, 0x01)], b2_script, 200_000_000, 1_500_000, 100, 2102)

    blocks_spec = [
        {"timestamp": 1_700_000_015_000, "txs": [tx1.hex()]},
        {"timestamp": 1_700_000_030_000, "txs": [tx2.hex()]},
    ]

    # First query roots & proofs from both C# and Rust.
    probe = cs.call({
        "op": "state_rpc_batch",
        "hardfork": "huyao",
        "blocks": blocks_spec,
        "calls": [
            {"method": "getstateroot", "params": [0]},
            {"method": "getstateroot", "params": [1]},
            {"method": "getstateroot", "params": [2]},
        ],
    })
    r0 = probe["responses"][0]["result"]["roothash"]
    r1 = probe["responses"][1]["result"]["roothash"]
    r2 = probe["responses"][2]["result"]["roothash"]
    missing_root = "0x" + ("ab" * 32)
    missing_contract = "0x" + ("ee" * 20)

    def b64(b: bytes) -> str:
        return base64.b64encode(b).decode("ascii")

    calls: list[tuple[str, str, list[Any]]] = [
        ("getstateheight", "getstateheight", []),
        ("getstateroot_0", "getstateroot", [0]),
        ("getstateroot_1", "getstateroot", [1]),
        ("getstateroot_2", "getstateroot", [2]),
        ("getstateroot_oob", "getstateroot", [99]),
        # Historical vs current state
        ("getstate_h1_k2_old", "getstate", [r1, probe_hash, b64(b"k2")]),
        ("getstate_h2_k2_new", "getstate", [r2, probe_hash, b64(b"k2")]),
        ("getstate_h1_k3_exists", "getstate", [r1, probe_hash, b64(b"k3")]),
        ("getstate_h2_k3_deleted", "getstate", [r2, probe_hash, b64(b"k3")]),
        ("getstate_h1_k6_absent", "getstate", [r1, probe_hash, b64(b"k6")]),
        ("getstate_h2_k6_added", "getstate", [r2, probe_hash, b64(b"k6")]),
        ("getstate_h0_predates_contract", "getstate", [r0, probe_hash, b64(b"k1")]),
        ("getstate_missing_contract", "getstate", [r2, missing_contract, b64(b"k1")]),
        ("getstate_missing_root", "getstate", [missing_root, probe_hash, b64(b"k1")]),
        # Proofs
        ("getproof_h1_k2", "getproof", [r1, probe_hash, b64(b"k2")]),
        ("getproof_h2_k2", "getproof", [r2, probe_hash, b64(b"k2")]),
        ("getproof_h1_k3", "getproof", [r1, probe_hash, b64(b"k3")]),
        ("getproof_h2_k3_deleted", "getproof", [r2, probe_hash, b64(b"k3")]),
        ("getproof_h0_predates_contract", "getproof", [r0, probe_hash, b64(b"k1")]),
        ("getproof_missing_root", "getproof", [missing_root, probe_hash, b64(b"k1")]),
        # FindStates pagination & historical view
        ("findstates_h1_all", "findstates", [r1, probe_hash, b64(b"k")]),
        ("findstates_h2_all", "findstates", [r2, probe_hash, b64(b"k")]),
        ("findstates_h2_page1_count2", "findstates", [r2, probe_hash, b64(b"k"), "", 2]),
        ("findstates_h2_page2_from_k2", "findstates", [r2, probe_hash, b64(b"k"), b64(b"k2"), 2]),
        ("findstates_h2_single_k6", "findstates", [r2, probe_hash, b64(b"k6"), "", 10]),
        ("findstates_h2_from_deleted_k3", "findstates", [r2, probe_hash, b64(b"k"), b64(b"k3"), 10]),
        ("findstates_h2_all_contract_storage", "findstates", [r2, probe_hash, b64(b""), "", 100]),
        ("findstates_h2_count0_default", "findstates", [r2, probe_hash, b64(b"k"), "", 0]),
        ("findstates_h2_count_neg_default", "findstates", [r2, probe_hash, b64(b"k"), "", -1]),
        ("findstates_h2_empty_prefix_miss", "findstates", [r2, probe_hash, b64(b"zzz"), "", 10]),
        ("findstates_bad_from", "findstates", [r2, probe_hash, b64(b"k"), b64(b"x"), 10]),
        ("findstates_missing_contract", "findstates", [r2, missing_contract, b64(b"k")]),
        ("findstates_missing_root", "findstates", [missing_root, probe_hash, b64(b"k")]),
    ]

    req = {
        "op": "state_rpc_batch",
        "hardfork": "huyao",
        "blocks": blocks_spec,
        "calls": [{"method": m, "params": p} for _, m, p in calls],
    }
    cs_res = cs.call(req)
    rs_res = rs.call(req)
    if "harness_error" in cs_res or "harness_error" in rs_res:
        failures.append({
            "suite": "state-rpc",
            "name": "state_rpc_batch_setup",
            "diff": f"harness error: cs={cs_res.get('harness_error')} rs={rs_res.get('harness_error')}",
        })
        return 1

    cs_resps = cs_res["responses"]
    rs_resps = rs_res["responses"]

    def normalize_resp(v: Any, method: str) -> Any:
        out = json.loads(json.dumps(v))
        if isinstance(out, dict):
            res = out.get("result")
            if method == "getproof" and isinstance(res, str):
                out["result"] = _canonicalize_proof_b64(res)
            elif method == "findstates" and isinstance(res, dict):
                for pk in ("firstProof", "lastProof"):
                    if isinstance(res.get(pk), str):
                        res[pk] = _canonicalize_proof_b64(res[pk])
            if isinstance(out.get("error"), dict):
                # Normalize human-readable error `.data`/message wording on generic InvalidParams / InvalidOperation
                err_data = str(out["error"].get("data") or out["error"].get("message") or "")
                out["error"].pop("data", None)
                if out["error"].get("code") in (-32602, -2146233079):
                    out["error"]["code"] = -32602
                    out["error"]["message"] = "Invalid params"
                # Upstream C# v3.11.6 bug (StatePlugin.VerifyProof does not catch Trie.Resolve's
                # InvalidOperationException, which RpcServer v3.11.6 wraps into -32603); neo-rs
                # cleanly returns RpcError.InvalidProof (-607).
                elif (
                    method == "verifyproof"
                    and out["error"].get("code") == -32603
                    and "can't resolve hash when mpt get" in err_data
                ):
                    out["error"]["code"] = -607
                    out["error"]["message"] = "Invalid state proof"
        return out

    proof_checks: list[tuple[str, str, str, str | None]] = []
    for idx, (cname, method, params) in enumerate(calls):
        c_raw = cs_resps[idx]
        r_raw = rs_resps[idx]
        c_val = normalize_resp(c_raw, method)
        r_val = normalize_resp(r_raw, method)
        diff = api["first_diff"](c_val, r_val)
        if diff is not None:
            failures.append({
                "suite": "state-rpc",
                "name": cname,
                "diff": diff,
                "method": method,
                "params": params,
                "csharp": c_raw,
                "rust": r_raw,
            })
        for producer, replies in (("cs", cs_resps), ("rs", rs_resps)):
            for field, proof, expected in proof_values(req["calls"], replies, idx):
                proof_checks.append((f"cross_verify_{cname}_{producer}_{field}", params[0], proof, expected))

    # Verify cross-oracle proofs + negative proof checks (wrong root, tampered bytes).
    verify_calls = []
    for _, root_arg, proof_b64, _ in proof_checks:
        verify_calls.append({"method": "verifyproof", "params": [root_arg, proof_b64]})
    # Negative verifyproof cases
    sample_proof = next((proof for _, root, proof, _ in proof_checks if root == r1 and proof), "")
    if not sample_proof:
        failures.append({"suite": "state-rpc", "name": "missing_h1_proof", "diff": "no proof for height 1"})
        return len(calls) + 1
    tampered_bytes = bytearray(base64.b64decode(sample_proof))
    tampered_bytes[-1] ^= 0xFF
    tampered_b64 = base64.b64encode(bytes(tampered_bytes)).decode("ascii")
    neg_cases = [
        ("verifyproof_wrong_root", [r0, sample_proof]),
        ("verifyproof_tampered_bytes", [r1, tampered_b64]),
        ("verifyproof_malformed_garbage", [r1, base64.b64encode(b"\xff\xff\xff").decode("ascii")]),
    ]
    for _, vp in neg_cases:
        verify_calls.append({"method": "verifyproof", "params": vp})

    v_req = {
        "op": "state_rpc_batch",
        "hardfork": "huyao",
        "blocks": blocks_spec,
        "calls": verify_calls,
    }
    v_cs = cs.call(v_req)["responses"]
    v_rs = rs.call(v_req)["responses"]
    for idx, (vname, _, _, expected) in enumerate(proof_checks):
        c_val = normalize_resp(v_cs[idx], "verifyproof")
        r_val = normalize_resp(v_rs[idx], "verifyproof")
        diff = api["first_diff"](c_val, r_val)
        if diff is None and (not isinstance(expected, str) or c_val.get("result") != expected or c_val.get("error")):
            diff = f"verifyproof should return the stored value {expected!r}"
        if diff is not None:
            failures.append({
                "suite": "state-rpc",
                "name": vname,
                "diff": diff,
                "csharp": v_cs[idx],
                "rust": v_rs[idx],
            })
    base_neg = len(proof_checks)
    for j, (nname, _) in enumerate(neg_cases):
        c_val = normalize_resp(v_cs[base_neg + j], "verifyproof")
        r_val = normalize_resp(v_rs[base_neg + j], "verifyproof")
        diff = api["first_diff"](c_val, r_val)
        if diff is None and not c_val.get("error"):
            diff = "verifyproof should reject the invalid proof"
        if diff is not None:
            failures.append({
                "suite": "state-rpc",
                "name": nname,
                "diff": diff,
                "csharp": v_cs[base_neg + j],
                "rust": v_rs[base_neg + j],
            })

    return len(calls) + len(proof_checks) + len(neg_cases)
