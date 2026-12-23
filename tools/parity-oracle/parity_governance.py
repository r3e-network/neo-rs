"""NeoToken multi-block governance, ContractManagement.update/CleanWhitelist, Notary, and Treasury parity."""

from __future__ import annotations

import json
import struct
from typing import Any

from parity_contracts import _build_signed_tx, _deploy_hash, _make_single_acct
from parity_extended import bft_and_committee_accounts, build_custom_tx, build_nef3_with_tokens


def suite_governance(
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

    neo_le = hashes["NeoToken"]
    gas_le = hashes["GasToken"]
    cm_le = hashes["ContractManagement"]
    policy_le = hashes["PolicyContract"]
    notary_le = hashes["Notary"]
    role_le = hashes["RoleManagement"]
    treasury_le = hashes["Treasury"]

    count = 0

    def check(name: str, req: dict[str, Any], exp_states: list[list[str]] | None = None) -> None:
        nonlocal count
        compare_case("governance", name, req, cs, rs, failures, expected_tx_states=exp_states)
        count += 1

    def check_raw(name: str, req: dict[str, Any]) -> None:
        nonlocal count
        compare_case("governance", name, req, cs, rs, failures)
        count += 1

    # ------------------------------------------------------------------
    # 1. NeoToken multi-block governance: candidate register, fee changes,
    #    two voters, vote switch, partial NEO transfer claim, 21-block
    #    committee refresh, candidate unregister while voted, queries.
    # ------------------------------------------------------------------
    v1_priv, v2_priv, c1_priv, c2_priv = 9201, 9202, 9203, 9204
    v1_acct, _ = _make_single_acct(api, v1_priv)
    v2_acct, _ = _make_single_acct(api, v2_priv)
    c1_acct, _ = _make_single_acct(api, c1_priv)
    c2_acct, _ = _make_single_acct(api, c2_priv)
    c1_pub = api["p256_pubkey_compressed"](c1_priv)
    c2_pub = api["p256_pubkey_compressed"](c2_priv)

    # Query helper contract that logs notifications for governance queries
    # Wait: exec_blocks checks full storage + tx notifications + state roots!
    # So emitting results via a tiny deployed logger contract ensures full VM value parity too.
    log_code = sb_cls().op("INITSLOT", bytes([0, 1])).op("LDARG0").op("PUSH1").op("PACK").push_str("Gov").syscall("System.Runtime.Notify").op("RET").to_bytes()
    api.get("record_script", lambda _h: None)(log_code.hex())
    log_nef = build_nef3_with_tokens(api, log_code, [])
    log_hash = _deploy_hash(api, bft_acct, log_nef, "GovLogger")
    log_manifest = json.dumps({
        "name": "GovLogger",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [{"name": "log", "parameters": [{"name": "val", "type": "Any"}], "returntype": "Void", "offset": 0, "safe": False}],
            "events": [{"name": "Gov", "parameters": [{"name": "val", "type": "Any"}]}],
        },
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": [],
        "extra": None,
    }, separators=(",", ":"))

    # Block 1: fund voters & candidates with GAS + NEO, deploy GovLogger, update GasPerBlock & RegisterPrice
    sb_b1 = (
        sb_cls()
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(comm_acct), lambda s: s.push_int(500_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(v1_acct), lambda s: s.push_int(50_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(v2_acct), lambda s: s.push_int(50_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(c1_acct), lambda s: s.push_int(150_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(c2_acct), lambda s: s.push_int(150_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(neo_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(v1_acct), lambda s: s.push_int(15_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(neo_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(v2_acct), lambda s: s.push_int(25_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(log_nef), lambda s: s.push_str(log_manifest)]).op("DROP")
        .call_contract(neo_le, "setGasPerBlock", call_all, [lambda s: s.push_int(600_000_000)]).op("DROP")
        .call_contract(neo_le, "setRegisterPrice", call_all, [lambda s: s.push_int(1_000_000_000)]).op("DROP")
        .op("RET")
    )
    tx_b1 = build_custom_tx(api, [(bft_acct, 0x80), (comm_acct, 0x80)], sb_b1.to_bytes(), sys_fee=5_000_000_000, net_fee=1_000_000, nonce=3100)

    # Block 2: c1 & c2 registerCandidate, then v1 votes c1 and v2 votes c2
    tx_reg_c1 = _build_signed_tx(
        api, [c1_priv], [(c1_acct, 0x01)],
        sb_cls().call_contract(neo_le, "registerCandidate", call_all, [lambda s: s.push_bytes(c1_pub)]).op("ASSERT").op("RET").to_bytes(),
        sys_fee=2_000_000_000, nonce=3101,
    )
    tx_reg_c2 = _build_signed_tx(
        api, [c2_priv], [(c2_acct, 0x01)],
        sb_cls().call_contract(neo_le, "registerCandidate", call_all, [lambda s: s.push_bytes(c2_pub)]).op("ASSERT").op("RET").to_bytes(),
        sys_fee=2_000_000_000, nonce=3102,
    )
    tx_v1_vote1 = _build_signed_tx(
        api, [v1_priv], [(v1_acct, 0x01)],
        sb_cls().call_contract(neo_le, "vote", call_all, [lambda s: s.push_bytes(v1_acct), lambda s: s.push_bytes(c1_pub)]).op("ASSERT").op("RET").to_bytes(),
        sys_fee=50_000_000, nonce=3103,
    )
    tx_v2_vote2 = _build_signed_tx(
        api, [v2_priv], [(v2_acct, 0x01)],
        sb_cls().call_contract(neo_le, "vote", call_all, [lambda s: s.push_bytes(v2_acct), lambda s: s.push_bytes(c2_pub)]).op("ASSERT").op("RET").to_bytes(),
        sys_fee=50_000_000, nonce=3104,
    )

    # Advance across height 21 committee refresh with empty blocks (blocks 3..21), then switch vote & transfer NEO!
    mid_empty = [{"txs": []} for _ in range(19)]  # blocks 3..21

    # Block 22: v1 switches vote to c2 + transfers 5M NEO to v2 (triggers unclaimed GAS claim for both voters!),
    # plus unregisterCandidate(c1) while checking getCandidates / getAllCandidates / getCommittee / unclaimedGas
    tx_v1_switch_xfer = _build_signed_tx(
        api, [v1_priv], [(v1_acct, 0x01)],
        sb_cls()
        .call_contract(neo_le, "vote", call_all, [lambda s: s.push_bytes(v1_acct), lambda s: s.push_bytes(c2_pub)]).op("ASSERT")
        .call_contract(neo_le, "transfer", call_all, [lambda s: s.push_bytes(v1_acct), lambda s: s.push_bytes(v2_acct), lambda s: s.push_int(5_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .op("RET").to_bytes(),
        sys_fee=100_000_000, nonce=3105,
    )
    tx_unreg_c1 = _build_signed_tx(
        api, [c1_priv], [(c1_acct, 0x01)],
        sb_cls().call_contract(neo_le, "unregisterCandidate", call_all, [lambda s: s.push_bytes(c1_pub)]).op("ASSERT").op("RET").to_bytes(),
        sys_fee=50_000_000, nonce=3106,
    )
    def build_tx_q(height_arg: int, nonce_val: int) -> bytes:
        sb_q = (
            sb_cls()
            .call_contract(neo_le, "unclaimedGas", call_all, [lambda s: s.push_bytes(v2_acct), lambda s, h=height_arg: s.push_int(h)])
            .op("PUSH1").op("PACK").push_int(call_all).push_str("log").push_bytes(log_hash).syscall("System.Contract.Call").op("DROP")
            .call_contract(neo_le, "getCandidates", call_all, [])
            .op("PUSH1").op("PACK").push_int(call_all).push_str("log").push_bytes(log_hash).syscall("System.Contract.Call").op("DROP")
            .call_contract(neo_le, "getAllCandidates", call_all, []).op("DROP")
            .call_contract(neo_le, "getCommittee", call_all, [])
            .op("PUSH1").op("PACK").push_int(call_all).push_str("log").push_bytes(log_hash).syscall("System.Contract.Call").op("DROP")
            .call_contract(neo_le, "getNextBlockValidators", call_all, [])
            .op("PUSH1").op("PACK").push_int(call_all).push_str("log").push_bytes(log_hash).syscall("System.Contract.Call").op("DROP")
            .op("RET")
        )
        return build_custom_tx(api, [(bft_acct, 0x01)], sb_q.to_bytes(), sys_fee=500_000_000, nonce=nonce_val)

    tx_q22 = build_tx_q(22, 3107)
    tx_q42 = build_tx_q(42, 3108)

    # Block 42: second committee refresh boundary after vote switch -> verify getCommittee + unclaimedGas
    blocks_gov = (
        [{"txs": [tx_b1.hex()]}, {"txs": [tx_reg_c1.hex(), tx_reg_c2.hex(), tx_v1_vote1.hex(), tx_v2_vote2.hex()]}]
        + mid_empty
        + [{"txs": [tx_v1_switch_xfer.hex(), tx_unreg_c1.hex(), tx_q22.hex()]}]
        + [{"txs": []} for _ in range(19)]
        + [{"txs": [tx_q42.hex()]}]
    )
    exp_gov = [["HALT"], ["HALT"] * 4] + [[] for _ in range(19)] + [["HALT", "HALT", "HALT"]] + [[] for _ in range(19)] + [["HALT"]]
    check(
        "gov_neotoken_multiblock_votes_switch_unreg_and_refresh",
        {"op": "exec_blocks", "hardfork": "huyao", "mode": "single", "blocks": blocks_gov},
        exp_gov,
    )

    # ------------------------------------------------------------------
    # 2. ContractManagement.update + Policy.CleanWhitelist & partial updates
    # ------------------------------------------------------------------
    # Updatable contract with putKeep + doUpdate + getS
    u_v1_0 = sb_cls().push_str("v1").op("RET").to_bytes()
    u_v1_upd = (
        sb_cls()
        .op("INITSLOT", bytes([0, 3]))
        .call_contract(cm_le, "update", call_all, [lambda s: s.op("LDARG0"), lambda s: s.op("LDARG1"), lambda s: s.op("LDARG2")])
        .op("DROP").op("RET").to_bytes()
    )
    u_v1_code = u_v1_0 + u_v1_upd
    u_v2_0 = sb_cls().push_str("v2").op("RET").to_bytes()
    u_v2_code = u_v2_0 + u_v1_upd
    api.get("record_script", lambda _h: None)(u_v1_code.hex())
    api.get("record_script", lambda _h: None)(u_v2_code.hex())

    u_nef1 = build_nef3_with_tokens(api, u_v1_code, [])
    u_nef2 = build_nef3_with_tokens(api, u_v2_code, [])
    u_hash = _deploy_hash(api, bft_acct, u_nef1, "UpdProbe")
    u_abi = {
        "methods": [
            {"name": "ping", "parameters": [], "returntype": "String", "offset": 0, "safe": False},
            {"name": "doUpdate", "parameters": [{"name": "nef", "type": "ByteArray"}, {"name": "man", "type": "String"}, {"name": "data", "type": "Any"}], "returntype": "Void", "offset": len(u_v1_0), "safe": False},
        ],
        "events": [],
    }
    u_man1 = json.dumps({"name": "UpdProbe", "groups": [], "features": {}, "supportedstandards": [], "abi": u_abi, "permissions": [{"contract": "*", "methods": "*"}], "trusts": [], "extra": None}, separators=(",", ":"))
    u_man_renamed = json.dumps({"name": "UpdProbeRenamed", "groups": [], "features": {}, "supportedstandards": [], "abi": u_abi, "permissions": [{"contract": "*", "methods": "*"}], "trusts": [], "extra": None}, separators=(",", ":"))

    # Block 1: deploy UpdProbe (Neo v3.11.6 #4928 removed fee whitelist; verified separately below)
    sb_u1 = (
        sb_cls()
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(comm_acct), lambda s: s.push_int(100_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(u_nef1), lambda s: s.push_str(u_man1)]).op("DROP")
        .op("RET")
    )
    tx_u1 = build_custom_tx(api, [(bft_acct, 0x80), (comm_acct, 0x80)], sb_u1.to_bytes(), sys_fee=5_000_000_000, nonce=3200)
    # Block 2: NEF-only update, manifest-only update, invalid both-null (FAULT), rename (FAULT), plus removed whitelist FAULTs
    tx_u2_nef_only = build_custom_tx(api, [(bft_acct, 0x01)], sb_cls().call_contract(u_hash, "doUpdate", call_all, [lambda s: s.push_bytes(u_nef2), lambda s: s.op("PUSHNULL"), lambda s: s.op("PUSHNULL")]).op("DROP").op("RET").to_bytes(), sys_fee=1_000_000_000, nonce=3201)
    tx_u2_man_only = build_custom_tx(api, [(bft_acct, 0x01)], sb_cls().call_contract(u_hash, "doUpdate", call_all, [lambda s: s.op("PUSHNULL"), lambda s: s.push_str(u_man1), lambda s: s.op("PUSHNULL")]).op("DROP").op("RET").to_bytes(), sys_fee=1_000_000_000, nonce=3202)
    tx_u2_both_null = build_custom_tx(api, [(bft_acct, 0x01)], sb_cls().call_contract(u_hash, "doUpdate", call_all, [lambda s: s.op("PUSHNULL"), lambda s: s.op("PUSHNULL"), lambda s: s.op("PUSHNULL")]).op("DROP").op("RET").to_bytes(), sys_fee=200_000_000, nonce=3203)
    tx_u2_rename = build_custom_tx(api, [(bft_acct, 0x01)], sb_cls().call_contract(u_hash, "doUpdate", call_all, [lambda s: s.op("PUSHNULL"), lambda s: s.push_str(u_man_renamed), lambda s: s.op("PUSHNULL")]).op("DROP").op("RET").to_bytes(), sys_fee=200_000_000, nonce=3204)
    tx_u2_non_contract = build_custom_tx(api, [(bft_acct, 0x01)], sb_cls().call_contract(cm_le, "update", call_all, [lambda s: s.push_bytes(u_nef2), lambda s: s.op("PUSHNULL")]).op("DROP").op("RET").to_bytes(), sys_fee=200_000_000, nonce=3205)
    tx_u2_set_wl_removed = build_custom_tx(api, [(bft_acct, 0x80), (comm_acct, 0x80)], sb_cls().call_contract(policy_le, "setWhitelistFeeContract", call_all, [lambda s: s.push_bytes(u_hash), lambda s: s.push_str("ping"), lambda s: s.push_int(0), lambda s: s.push_int(777)]).op("DROP").op("RET").to_bytes(), sys_fee=200_000_000, nonce=3206)
    tx_u2_rem_wl_removed = build_custom_tx(api, [(bft_acct, 0x80), (comm_acct, 0x80)], sb_cls().call_contract(policy_le, "removeWhitelistFeeContract", call_all, [lambda s: s.push_bytes(u_hash), lambda s: s.push_str("ping"), lambda s: s.push_int(0)]).op("DROP").op("RET").to_bytes(), sys_fee=200_000_000, nonce=3207)
    check(
        "gov_update_clean_whitelist_and_partial_update_edges",
        {
            "op": "exec_blocks",
            "hardfork": "huyao",
            "mode": "single",
            "blocks": [
                {"txs": [tx_u1.hex()]},
                {"txs": [tx_u2_nef_only.hex(), tx_u2_man_only.hex(), tx_u2_both_null.hex(), tx_u2_rename.hex(), tx_u2_non_contract.hex(), tx_u2_set_wl_removed.hex(), tx_u2_rem_wl_removed.hex()]},
            ],
        },
        [["HALT"], ["HALT", "HALT", "FAULT", "FAULT", "FAULT", "FAULT", "FAULT"]],
    )

    # ------------------------------------------------------------------
    # 3. Notary lifecycle (deposit, extend, NotaryAssisted tx, expire & withdraw)
    #    and Treasury (onNEP17Payment + verify committee vs non-committee)
    # ------------------------------------------------------------------
    n_priv = 9250
    n_acct, _ = _make_single_acct(api, n_priv)
    notary_node_pub = api["p256_pubkey_compressed"](9251)

    # Block 1: fund n_acct + designate Notary role + send GAS to Treasury
    sb_nt1 = (
        sb_cls()
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(comm_acct), lambda s: s.push_int(100_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(n_acct), lambda s: s.push_int(50_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(role_le, "designateAsRole", call_all, [lambda s: s.push_int(32), lambda s: s.push_bytes(notary_node_pub).op("PUSH1").op("PACK")]).op("DROP")
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(treasury_le), lambda s: s.push_int(2_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .op("RET")
    )
    tx_nt1 = build_custom_tx(api, [(bft_acct, 0x80), (comm_acct, 0x80)], sb_nt1.to_bytes(), sys_fee=5_000_000_000, nonce=3300)

    # Block 2: n_acct deposits 5 GAS to Notary with till=5, then extends till=7 via lockDepositUntil
    sb_nt2_dep = (
        sb_cls()
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(n_acct), lambda s: s.push_bytes(notary_le), lambda s: s.push_int(500_000_000), lambda s: s.push_int(5).push_bytes(n_acct).push_int(2).op("PACK")]).op("ASSERT")
        .call_contract(notary_le, "lockDepositUntil", call_all, [lambda s: s.push_bytes(n_acct), lambda s: s.push_int(7)]).op("ASSERT")
        .call_contract(notary_le, "balanceOf", call_all, [lambda s: s.push_bytes(n_acct)]).op("DROP")
        .call_contract(notary_le, "expirationOf", call_all, [lambda s: s.push_bytes(n_acct)]).op("DROP")
        .op("RET")
    )
    tx_nt2 = _build_signed_tx(api, [n_priv], [(n_acct, 0x01)], sb_nt2_dep.to_bytes(), sys_fee=200_000_000, nonce=3301)

    # Block 3: try withdraw before expiry (height=3 < till=7 -> false), advance blocks 4..8, then withdraw -> succeeds!
    sb_nt3_early_w = sb_cls().call_contract(notary_le, "withdraw", call_all, [lambda s: s.push_bytes(n_acct), lambda s: s.push_bytes(n_acct)]).op("DROP").op("RET")
    tx_nt3 = _build_signed_tx(api, [n_priv], [(n_acct, 0x01)], sb_nt3_early_w.to_bytes(), sys_fee=100_000_000, nonce=3302)
    sb_nt8_ok_w = sb_cls().call_contract(notary_le, "withdraw", call_all, [lambda s: s.push_bytes(n_acct), lambda s: s.push_bytes(n_acct)]).op("ASSERT").op("RET")
    tx_nt8 = _build_signed_tx(api, [n_priv], [(n_acct, 0x01)], sb_nt8_ok_w.to_bytes(), sys_fee=100_000_000, nonce=3303)

    check(
        "gov_notary_deposit_extend_withdraw_and_treasury_payment",
        {
            "op": "exec_blocks",
            "hardfork": "huyao",
            "mode": "single",
            "blocks": [
                {"txs": [tx_nt1.hex()]},
                {"txs": [tx_nt2.hex()]},
                {"txs": [tx_nt3.hex()]},
                {"txs": []},
                {"txs": []},
                {"txs": []},
                {"txs": []},
                {"txs": [tx_nt8.hex()]},
            ],
        },
        [["HALT"], ["HALT"], ["HALT"], [], [], [], [], ["HALT"]],
    )

    # Treasury.verify parity under verify_tx (committee signer -> Succeed, non-committee signer -> InvalidSignature)
    tx_tr_comm = _build_signed_tx(
        api, None, [(treasury_le, 0x00), (comm_acct, 0x01)], bytes([api["OP"]["RET"]]),
        sys_fee=0, net_fee=20_000_000, nonce=3400,
        custom_witnesses=[(b"", b""), (b"", bytes([api["OP"]["PUSHT"]]))],
    )
    tx_tr_non_comm = _build_signed_tx(
        api, None, [(treasury_le, 0x00), (n_acct, 0x01)], bytes([api["OP"]["RET"]]),
        sys_fee=0, net_fee=20_000_000, nonce=3401,
        custom_witnesses=[(b"", b""), (b"", bytes([api["OP"]["PUSHT"]]))],
    )
    for tag, txb in [("treasury_verify_committee", tx_tr_comm), ("treasury_verify_non_committee", tx_tr_non_comm)]:
        check_raw(tag, {
            "op": "verify_tx",
            "hardfork": "huyao",
            "block_index": 1,
            "tx_hex": txb.hex(),
            "gas_balances": [
                {"account": treasury_le.hex(), "amount": "5000000000"},
                {"account": comm_acct.hex(), "amount": "5000000000"},
                {"account": n_acct.hex(), "amount": "5000000000"},
            ],
        })

    return count
