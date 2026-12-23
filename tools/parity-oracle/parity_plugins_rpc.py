"""ApplicationLogs + TokensTracker plugin RPC differential (C# v3.11.3 vs neo-rs)."""

from __future__ import annotations

import base64
import hashlib
import json
from typing import Any

from parity_contracts import _deploy_hash
from parity_extended import bft_and_committee_accounts, build_custom_tx, build_nef3_with_tokens
from parity_rpc import base58_check_encode, uint160_str, uint256_str


def _make_nep17(api: dict[str, Any]) -> tuple[bytes, str]:
    """Minimal NEP-17 contract: symbol, decimals, totalSupply, balanceOf, transfer, mint, burn."""
    sb = api["ScriptBuilder"]
    p_sym = sb().push_str("MTK").op("RET").to_bytes()
    off_dec = len(p_sym)
    p_dec = sb().push_int(8).op("RET").to_bytes()
    off_tot = off_dec + len(p_dec)
    p_tot = sb().push_str("tot").syscall("System.Storage.GetReadOnlyContext").syscall("System.Storage.Get").op("DUP").op("ISNULL").op("JMPIF", bytes([3])).op("RET").op("DROP").push_int(0).op("RET").to_bytes()
    off_bal = off_tot + len(p_tot)
    p_bal = sb().op("INITSLOT", bytes([0, 1])).op("LDARG0").syscall("System.Storage.GetReadOnlyContext").syscall("System.Storage.Get").op("DUP").op("ISNULL").op("JMPIF", bytes([5])).op("CONVERT", bytes([0x21])).op("RET").op("DROP").push_int(0).op("RET").to_bytes()
    off_mint = off_bal + len(p_bal)
    # mint(to, amount): updates balance[to] += amount, tot += amount, emits Transfer(null, to, amount)
    p_mint = (
        sb().op("INITSLOT", bytes([0, 2]))
        .op("LDARG0").syscall("System.Storage.GetReadOnlyContext").syscall("System.Storage.Get")
        .op("DUP").op("ISNULL").op("JMPIFNOT", bytes([4])).op("DROP").push_int(0)
        .op("LDARG1").op("ADD")
        .op("LDARG0").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .push_str("tot").syscall("System.Storage.GetReadOnlyContext").syscall("System.Storage.Get")
        .op("DUP").op("ISNULL").op("JMPIFNOT", bytes([4])).op("DROP").push_int(0)
        .op("LDARG1").op("ADD")
        .push_str("tot").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .op("LDARG1").op("LDARG0").op("PUSHNULL").op("PUSH3").op("PACK").push_str("Transfer").syscall("System.Runtime.Notify")
        .op("RET").to_bytes()
    )
    # Double-check jump lengths: DROP(1)+PUSH0(1)=2 => next op after JMPIFNOT(2) is offset +2+2=4. YES!
    off_burn = off_mint + len(p_mint)
    p_burn = (
        sb().op("INITSLOT", bytes([0, 2]))
        .op("LDARG0").syscall("System.Storage.GetReadOnlyContext").syscall("System.Storage.Get")
        .op("DUP").op("ISNULL").op("JMPIFNOT", bytes([4])).op("DROP").push_int(0)
        .op("LDARG1").op("SUB")
        .op("LDARG0").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .push_str("tot").syscall("System.Storage.GetReadOnlyContext").syscall("System.Storage.Get")
        .op("DUP").op("ISNULL").op("JMPIFNOT", bytes([4])).op("DROP").push_int(0)
        .op("LDARG1").op("SUB")
        .push_str("tot").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .op("LDARG1").op("PUSHNULL").op("LDARG0").op("PUSH3").op("PACK").push_str("Transfer").syscall("System.Runtime.Notify")
        .op("RET").to_bytes()
    )
    off_xfer = off_burn + len(p_burn)
    # transfer(from, to, amount, data) -> bool (supports self-transfer cleanly!)
    p_xfer = (
        sb().op("INITSLOT", bytes([0, 4]))
        .op("LDARG0").syscall("System.Storage.GetReadOnlyContext").syscall("System.Storage.Get")
        .op("DUP").op("ISNULL").op("JMPIFNOT", bytes([4])).op("DROP").push_int(0)
        .op("LDARG2").op("SUB")
        .op("LDARG0").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .op("LDARG1").syscall("System.Storage.GetReadOnlyContext").syscall("System.Storage.Get")
        .op("DUP").op("ISNULL").op("JMPIFNOT", bytes([4])).op("DROP").push_int(0)
        .op("LDARG2").op("ADD")
        .op("LDARG1").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .op("LDARG2").op("LDARG1").op("LDARG0").op("PUSH3").op("PACK").push_str("Transfer").syscall("System.Runtime.Notify")
        .op("PUSHT").op("RET").to_bytes()
    )
    code = p_sym + p_dec + p_tot + p_bal + p_mint + p_burn + p_xfer
    nef = build_nef3_with_tokens(api, code, [])
    manifest = json.dumps({
        "name": "MockNep17",
        "groups": [],
        "features": {},
        "supportedstandards": ["NEP-17"],
        "abi": {
            "methods": [
                {"name": "symbol", "parameters": [], "returntype": "String", "offset": 0, "safe": True},
                {"name": "decimals", "parameters": [], "returntype": "Integer", "offset": off_dec, "safe": True},
                {"name": "totalSupply", "parameters": [], "returntype": "Integer", "offset": off_tot, "safe": True},
                {"name": "balanceOf", "parameters": [{"name": "account", "type": "Hash160"}], "returntype": "Integer", "offset": off_bal, "safe": True},
                {"name": "mint", "parameters": [{"name": "to", "type": "Hash160"}, {"name": "amount", "type": "Integer"}], "returntype": "Void", "offset": off_mint, "safe": False},
                {"name": "burn", "parameters": [{"name": "from", "type": "Hash160"}, {"name": "amount", "type": "Integer"}], "returntype": "Void", "offset": off_burn, "safe": False},
                {"name": "transfer", "parameters": [{"name": "from", "type": "Hash160"}, {"name": "to", "type": "Hash160"}, {"name": "amount", "type": "Integer"}, {"name": "data", "type": "Any"}], "returntype": "Boolean", "offset": off_xfer, "safe": False},
            ],
            "events": [
                {"name": "Transfer", "parameters": [{"name": "from", "type": "Hash160"}, {"name": "to", "type": "Hash160"}, {"name": "amount", "type": "Integer"}]},
            ],
        },
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": [],
        "extra": None,
    }, separators=(",", ":"))
    return nef, manifest


def _make_nep11(api: dict[str, Any]) -> tuple[bytes, str]:
    """Minimal non-divisible NEP-11 NFT contract."""
    sb = api["ScriptBuilder"]
    p_sym = sb().push_str("MNFT").op("RET").to_bytes()
    off_dec = len(p_sym)
    p_dec = sb().push_int(0).op("RET").to_bytes()
    off_bal = off_dec + len(p_dec)
    p_bal = sb().op("INITSLOT", bytes([0, 1])).push_int(1).op("RET").to_bytes()
    off_owner = off_bal + len(p_bal)
    p_owner = sb().op("INITSLOT", bytes([0, 1])).op("LDARG0").syscall("System.Storage.GetReadOnlyContext").syscall("System.Storage.Get").op("RET").to_bytes()
    off_props = off_owner + len(p_owner)
    p_props = (
        sb().op("INITSLOT", bytes([0, 1]))
        .op("NEWMAP")
        .op("DUP").push_str("name").push_str("NeoNFT").op("SETITEM")
        .op("DUP").push_str("description").push_str("Parity NFT").op("SETITEM")
        .op("DUP").push_str("image").push_str("https://neo.org/nft.png").op("SETITEM")
        .op("DUP").push_str("tokenURI").push_str("https://neo.org/nft.json").op("SETITEM")
        .op("RET").to_bytes()
    )
    off_mint = off_props + len(p_props)
    p_mint = (
        sb().op("INITSLOT", bytes([0, 2]))
        .op("LDARG0").op("LDARG1").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .op("LDARG1").push_int(1).op("LDARG0").op("PUSHNULL").op("PUSH4").op("PACK").push_str("Transfer").syscall("System.Runtime.Notify")
        .op("RET").to_bytes()
    )
    off_xfer = off_mint + len(p_mint)
    # transfer(to, tokenId, data): Transfer event is (from, to, amount, tokenId).
    p_xfer = (
        sb().op("INITSLOT", bytes([1, 3]))  # local0=from, arg0=to, arg1=tokenId, arg2=data
        .op("LDARG1").syscall("System.Storage.GetReadOnlyContext").syscall("System.Storage.Get").op("STLOC0")
        .op("LDARG0").op("LDARG1").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .op("LDARG1").push_int(1).op("LDARG0").op("LDLOC0").op("PUSH4").op("PACK").push_str("Transfer").syscall("System.Runtime.Notify")
        .op("PUSHT").op("RET").to_bytes()
    )
    off_burn = off_xfer + len(p_xfer)
    p_burn = (
        sb().op("INITSLOT", bytes([1, 1]))
        .op("LDARG0").syscall("System.Storage.GetReadOnlyContext").syscall("System.Storage.Get").op("STLOC0")
        .op("LDARG0").syscall("System.Storage.GetContext").syscall("System.Storage.Delete")
        .op("LDARG0").push_int(1).op("PUSHNULL").op("LDLOC0").op("PUSH4").op("PACK").push_str("Transfer").syscall("System.Runtime.Notify")
        .op("RET").to_bytes()
    )
    code = p_sym + p_dec + p_bal + p_owner + p_props + p_mint + p_xfer + p_burn
    nef = build_nef3_with_tokens(api, code, [])
    manifest = json.dumps({
        "name": "MockNep11",
        "groups": [],
        "features": {},
        "supportedstandards": ["NEP-11"],
        "abi": {
            "methods": [
                {"name": "symbol", "parameters": [], "returntype": "String", "offset": 0, "safe": True},
                {"name": "decimals", "parameters": [], "returntype": "Integer", "offset": off_dec, "safe": True},
                {"name": "balanceOf", "parameters": [{"name": "owner", "type": "Hash160"}], "returntype": "Integer", "offset": off_bal, "safe": True},
                {"name": "ownerOf", "parameters": [{"name": "tokenId", "type": "ByteArray"}], "returntype": "Hash160", "offset": off_owner, "safe": True},
                {"name": "properties", "parameters": [{"name": "tokenId", "type": "ByteArray"}], "returntype": "Map", "offset": off_props, "safe": True},
                {"name": "mint", "parameters": [{"name": "to", "type": "Hash160"}, {"name": "tokenId", "type": "ByteArray"}], "returntype": "Void", "offset": off_mint, "safe": False},
                {"name": "transfer", "parameters": [{"name": "to", "type": "Hash160"}, {"name": "tokenId", "type": "ByteArray"}, {"name": "data", "type": "Any"}], "returntype": "Boolean", "offset": off_xfer, "safe": False},
                {"name": "burn", "parameters": [{"name": "tokenId", "type": "ByteArray"}], "returntype": "Void", "offset": off_burn, "safe": False},
            ],
            "events": [
                {"name": "Transfer", "parameters": [{"name": "from", "type": "Hash160"}, {"name": "to", "type": "Hash160"}, {"name": "amount", "type": "Integer"}, {"name": "tokenId", "type": "ByteArray"}]},
            ],
        },
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": [],
        "extra": None,
    }, separators=(",", ":"))
    return nef, manifest


def _make_cycle_contract(api: dict[str, Any]) -> tuple[bytes, str]:
    """Minimal contract that emits a self-referential Array notification."""
    sb = api["ScriptBuilder"]
    code = (
        sb()
        .op("INITSLOT", bytes([1, 0]))
        .op("NEWARRAY0").op("STLOC0")
        .op("LDLOC0").op("LDLOC0").op("APPEND")
        .op("LDLOC0").op("PUSH1").op("PACK")
        .push_str("Cycle")
        .syscall("System.Runtime.Notify")
        .op("RET")
        .to_bytes()
    )
    nef = build_nef3_with_tokens(api, code, [])
    manifest = json.dumps({
        "name": "MockCycle",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [{"name": "emit", "parameters": [], "returntype": "Void", "offset": 0, "safe": False}],
            "events": [{"name": "Cycle", "parameters": [{"name": "x", "type": "Array"}]}],
        },
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": [],
        "extra": None,
    }, separators=(",", ":"))
    return nef, manifest


def _norm_log(resp: Any) -> Any:
    out = json.loads(json.dumps(resp))
    if isinstance(out, dict):
        res = out.get("result")
        if isinstance(res, dict) and isinstance(res.get("executions"), list):
            for ex in res["executions"]:
                if isinstance(ex, dict) and ex.get("vmstate") == "FAULT" and ex.get("exception"):
                    ex["exception"] = "<FAULT_MSG>"
        err = out.get("error")
        if isinstance(err, dict):
            code = err.get("code")
            msg = str(err.get("message", ""))
            if code in (-32602, -2147024809) or (code == -2146233033 and "Failed to convert hex string to bytes" in msg):
                err["code"] = -32602
                err["message"] = "<INVALID_PARAMS_MSG>"
                err.pop("data", None)
    return out


def suite_plugins_rpc(
    api: dict[str, Any],
    cs: Any,
    rs: Any,
    hashes: dict[str, bytes],
    failures: list[dict[str, Any]],
) -> int:
    sb = api["ScriptBuilder"]
    call_all = api["CALL_ALL"]
    hash160_fn = api["hash160"]
    cm_le = hashes["ContractManagement"]
    gas_le = hashes["GasToken"]
    neo_le = hashes["NeoToken"]
    bft_acct, comm_acct = bft_and_committee_accounts(sb, hash160_fn)

    acct1 = hash160_fn(sb().push_int(1).op("RET").to_bytes())
    acct2 = hash160_fn(sb().push_int(2).op("RET").to_bytes())
    bft_addr = base58_check_encode(0x35, bft_acct)
    a1_addr = base58_check_encode(0x35, acct1)
    a2_addr = base58_check_encode(0x35, acct2)

    nep17_nef, nep17_man = _make_nep17(api)
    nep17_hash = _deploy_hash(api, bft_acct, nep17_nef, "MockNep17")
    nep11_nef, nep11_man = _make_nep11(api)
    nep11_hash = _deploy_hash(api, bft_acct, nep11_nef, "MockNep11")
    cyc_nef, cyc_man = _make_cycle_contract(api)
    cyc_hash = _deploy_hash(api, bft_acct, cyc_nef, "MockCycle")

    tok1 = b"tok1"
    tok2 = b"tok2"
    tok1_hex = tok1.hex()
    tok_missing_hex = b"nope".hex()
    tok1_b64 = base64.b64encode(tok1).decode("ascii")

    # Block 1 (ts=1_700_000_015_000): deploy NEP-17, NEP-11, and MockCycle; native GAS/NEO transfers; mint
    b1_sb = (
        sb()
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(nep17_nef), lambda s: s.push_str(nep17_man)]).op("DROP")
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(nep11_nef), lambda s: s.push_str(nep11_man)]).op("DROP")
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(cyc_nef), lambda s: s.push_str(cyc_man)]).op("DROP")
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(acct1), lambda s: s.push_int(100_0000_0000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(neo_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(acct1), lambda s: s.push_int(500), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(nep17_hash, "mint", call_all, [lambda s: s.push_bytes(acct1), lambda s: s.push_int(1000)]).op("DROP")
        .call_contract(nep11_hash, "mint", call_all, [lambda s: s.push_bytes(acct1), lambda s: s.push_bytes(tok1)]).op("DROP")
        .call_contract(nep11_hash, "mint", call_all, [lambda s: s.push_bytes(acct1), lambda s: s.push_bytes(tok2)]).op("DROP")
        .op("RET")
    )
    tx1 = build_custom_tx(api, [(bft_acct, 0x80), (comm_acct, 0x80)], b1_sb.to_bytes(), sys_fee=50_0000_0000, net_fee=500_000, nonce=6001)
    tx1_h = uint256_str(hashlib.sha256(tx1[:-7]).digest())

    # Block 2 (ts=1_700_000_030_000): NEP-17 transfer + self-transfer + burn, NFT transfer + burn, FAULT tx (must NOT track)
    b2_ok_sb = (
        sb()
        .call_contract(nep17_hash, "transfer", call_all, [lambda s: s.push_bytes(acct1), lambda s: s.push_bytes(acct2), lambda s: s.push_int(250), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(nep17_hash, "transfer", call_all, [lambda s: s.push_bytes(acct1), lambda s: s.push_bytes(acct1), lambda s: s.push_int(10), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(nep17_hash, "burn", call_all, [lambda s: s.push_bytes(acct2), lambda s: s.push_int(50)]).op("DROP")
        .call_contract(nep11_hash, "transfer", call_all, [lambda s: s.push_bytes(acct2), lambda s: s.push_bytes(tok1), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(nep11_hash, "burn", call_all, [lambda s: s.push_bytes(tok2)]).op("DROP")
        .op("RET")
    )
    tx2 = build_custom_tx(api, [(bft_acct, 0x80), (acct1, 0x80), (acct2, 0x80)], b2_ok_sb.to_bytes(), sys_fee=10_0000_0000, net_fee=500_000, nonce=6002)
    tx2_h = uint256_str(hashlib.sha256(tx2[:-10]).digest())

    # FAULT tx that emits a Transfer before ABORTing — must NOT show up in TokensTracker!
    tx_fault_sb = (
        sb()
        .call_contract(nep17_hash, "transfer", call_all, [lambda s: s.push_bytes(acct1), lambda s: s.push_bytes(acct2), lambda s: s.push_int(999), lambda s: s.op("PUSHNULL")]).op("DROP")
        .op("ABORT")
    )
    tx_fault = build_custom_tx(api, [(bft_acct, 0x80), (acct1, 0x80)], tx_fault_sb.to_bytes(), sys_fee=10_0000_0000, net_fee=500_000, nonce=6003)
    tx_fault_h = uint256_str(hashlib.sha256(tx_fault[:-7]).digest())

    # Cyclic notification stack emitted by deployed MockCycle contract.
    tx_cyc_sb = sb().call_contract(cyc_hash, "emit", call_all, []).op("RET")
    tx_cyc = build_custom_tx(api, [(bft_acct, 0x80)], tx_cyc_sb.to_bytes(), sys_fee=1_0000_0000, net_fee=500_000, nonce=6004)
    tx_cyc_h = uint256_str(hashlib.sha256(tx_cyc[:-4]).digest())

    blocks_spec = [
        {"timestamp": 1_700_000_015_000, "txs": [tx1.hex()]},
        {"timestamp": 1_700_000_030_000, "txs": [tx2.hex(), tx_fault.hex(), tx_cyc.hex()]},
    ]

    # Query block hashes first
    probe = cs.call({"op": "plugins_rpc_batch", "hardfork": "huyao", "blocks": blocks_spec, "calls": []})
    b1_hash = probe["per_block"][1]["hash"]
    b2_hash = probe["per_block"][2]["hash"]

    calls: list[tuple[str, str, list[Any]]] = [
        ("applog_block1_all", "getapplicationlog", [b1_hash]),
        ("applog_block1_onpersist", "getapplicationlog", [b1_hash, "OnPersist"]),
        ("applog_block1_system", "getapplicationlog", [b1_hash, "System"]),
        ("applog_block1_all_trigger", "getapplicationlog", [b1_hash, "All"]),
        ("applog_block2_postpersist", "getapplicationlog", [b2_hash, "PostPersist"]),
        ("applog_tx1", "getapplicationlog", [tx1_h]),
        ("applog_tx2", "getapplicationlog", [tx2_h]),
        ("applog_tx_fault", "getapplicationlog", [tx_fault_h]),
        ("applog_tx_cyclic_notify", "getapplicationlog", [tx_cyc_h]),
        ("applog_tx1_bad_trigger", "getapplicationlog", [tx1_h, "NoSuchTrigger"]),
        ("applog_unknown_hash", "getapplicationlog", ["0x" + ("dd" * 32)]),
        # NEP-17 (including bft_addr OnPersist/PostPersist system transfer txhash = block.hash in v3.11.6)
        ("nep17_bal_bft", "getnep17balances", [bft_addr]),
        ("nep17_bal_a1", "getnep17balances", [a1_addr]),
        ("nep17_bal_a2", "getnep17balances", [a2_addr]),
        ("nep17_xfer_bft_window", "getnep17transfers", [bft_addr, 1_700_000_000_000, 1_700_000_050_000]),
        ("nep17_xfer_a1_window", "getnep17transfers", [a1_addr, 1_700_000_000_000, 1_700_000_050_000]),
        ("nep17_xfer_a1_only_b2", "getnep17transfers", [a1_addr, 1_700_000_020_000, 1_700_000_050_000]),
        ("nep17_xfer_a2_window", "getnep17transfers", [a2_addr, 1_700_000_000_000, 1_700_000_050_000]),
        ("nep17_xfer_empty_window", "getnep17transfers", [a1_addr, 1_600_000_000_000, 1_600_000_010_000]),
        # NEP-11
        ("nep11_bal_a1", "getnep11balances", [a1_addr]),
        ("nep11_bal_a2", "getnep11balances", [a2_addr]),
        ("nep11_xfer_a1_window", "getnep11transfers", [a1_addr, 1_700_000_000_000, 1_700_000_050_000]),
        ("nep11_xfer_a2_window", "getnep11transfers", [a2_addr, 1_700_000_000_000, 1_700_000_050_000]),
        ("nep11_props_tok1", "getnep11properties", [uint160_str(nep11_hash), tok1_hex]),
        ("nep11_props_missing_tok", "getnep11properties", [uint160_str(nep11_hash), tok_missing_hex]),
        ("nep11_props_non_nft", "getnep11properties", [uint160_str(gas_le), tok1_hex]),
        ("nep11_props_b64_invalid_hex", "getnep11properties", [uint160_str(nep11_hash), tok1_b64]),
    ]

    req = {
        "op": "plugins_rpc_batch",
        "hardfork": "huyao",
        "blocks": blocks_spec,
        "calls": [{"method": m, "params": p} for _, m, p in calls],
    }
    c_batch = cs.call(req)
    r_batch = rs.call(req)
    if "harness_error" in c_batch or "harness_error" in r_batch:
        failures.append({
            "suite": "plugins-rpc",
            "name": "plugins_rpc_setup",
            "diff": f"harness error: cs={c_batch.get('harness_error')} rs={r_batch.get('harness_error')}",
        })
        return 1

    for idx, (cname, method, params) in enumerate(calls):
        c_raw = c_batch["responses"][idx]
        r_raw = r_batch["responses"][idx]
        diff = api["first_diff"](_norm_log(c_raw), _norm_log(r_raw))
        if diff is not None:
            failures.append({
                "suite": "plugins-rpc",
                "name": cname,
                "method": method,
                "params": params,
                "diff": diff,
                "csharp": c_raw,
                "rust": r_raw,
            })

    return len(calls)
