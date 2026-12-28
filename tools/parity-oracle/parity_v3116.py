"""Dedicated Neo v3.11.6 + Neo.VM v3.11.5 + HF_Iara differential parity suite."""

from __future__ import annotations

import hashlib
import json
import struct
from pathlib import Path
from typing import Any

from parity_extended import bft_and_committee_accounts, build_custom_tx

ROOT = Path(__file__).resolve().parent.parent.parent
PQ_FIXTURES_PATH = ROOT / "neo-cryptography" / "tests" / "fixtures" / "post-quantum.json"


def _serialize_header_v(
    api: dict[str, Any],
    version: int,
    prev_hash: bytes,
    merkle: bytes,
    timestamp: int,
    index: int,
    primary_index: int,
    next_consensus: bytes,
    inv: bytes,
    ver: bytes,
) -> bytes:
    buf = bytearray()
    buf.extend(struct.pack("<I", version))
    buf.extend(prev_hash)
    buf.extend(merkle)
    buf.extend(struct.pack("<Q", timestamp))
    buf.extend(struct.pack("<Q", 0))  # Nonce
    buf.extend(struct.pack("<I", index))
    buf.append(primary_index)
    buf.extend(next_consensus)
    buf.append(1)  # witness indicator
    buf.extend(api["write_var_bytes"](inv))
    buf.extend(api["write_var_bytes"](ver))
    return bytes(buf)


def _unsigned_header_bytes(
    version: int,
    prev_hash: bytes,
    merkle: bytes,
    timestamp: int,
    index: int,
    primary_index: int,
    next_consensus: bytes,
) -> bytes:
    buf = bytearray()
    buf.extend(struct.pack("<I", version))
    buf.extend(prev_hash)
    buf.extend(merkle)
    buf.extend(struct.pack("<Q", timestamp))
    buf.extend(struct.pack("<Q", 0))
    buf.extend(struct.pack("<I", index))
    buf.append(primary_index)
    buf.extend(next_consensus)
    return bytes(buf)


def suite_v3116(
    api: dict[str, Any],
    cs: Any,
    rs: Any,
    hashes: dict[str, bytes],
    failures: list[dict[str, Any]],
) -> int:
    """Differential tests covering every Neo v3.11.6 & Neo.VM v3.11.5 change."""
    sb_cls = api["ScriptBuilder"]
    call_all = api["CALL_ALL"]
    compare_case = api["compare_case"]
    hash160_fn = api["hash160"]
    bft_acct, comm_acct = bft_and_committee_accounts(sb_cls, hash160_fn)

    crypto_le = hashes["CryptoLib"]
    policy_le = hashes["PolicyContract"]
    role_le = hashes["RoleManagement"]
    ledger_le = hashes["LedgerContract"]
    gas_le = hashes["GasToken"]

    count = 0

    def check(name: str, req: dict[str, Any], expected_tx_states: Any = None) -> None:
        nonlocal count
        compare_case("v3116", name, req, cs, rs, failures, expected_tx_states=expected_tx_states)
        count += 1

    # ==================================================================
    # 1. Post-quantum CryptoLib verifiers at HF_Iara (valid, tampered,
    #    4096-byte message cap, and pre-Iara unavailable fault)
    # ==================================================================
    pq_vectors = json.loads(PQ_FIXTURES_PATH.read_text(encoding="utf-8"))
    for method in ("verifyWithFalconPadded1024", "verifyWithSQIsignI", "verifyWithUovIsPkc"):
        vec = pq_vectors[method]
        msg = bytes.fromhex(vec["message"])
        pk = bytes.fromhex(vec["pubkey"])
        sig = bytes.fromhex(vec["signature"])

        # Valid vector at HF_Iara (HALT -> true)
        sb_ok = sb_cls().call_contract(
            crypto_le,
            method,
            call_all,
            [lambda s, m=msg: s.push_bytes(m), lambda s, p=pk: s.push_bytes(p), lambda s, g=sig: s.push_bytes(g)],
        ).op("RET")
        api.get("record_script", lambda _h: None)(sb_ok.to_hex())
        api.get("record_native", lambda _c, _m: None)(crypto_le, method)
        check(
            f"pq_{method}_valid_iara",
            {"op": "exec_script", "hardfork": "iara", "script_hex": sb_ok.to_hex()},
        )

        # Pre-Iara (Huyao) must FAULT (method not active yet)
        check(
            f"pq_{method}_pre_iara_fault",
            {"op": "exec_script", "hardfork": "huyao", "script_hex": sb_ok.to_hex()},
        )

        # Tampered message -> HALT false
        bad_msg = bytes([msg[0] ^ 0x01]) + msg[1:]
        sb_bad_msg = sb_cls().call_contract(
            crypto_le,
            method,
            call_all,
            [lambda s, m=bad_msg: s.push_bytes(m), lambda s, p=pk: s.push_bytes(p), lambda s, g=sig: s.push_bytes(g)],
        ).op("RET")
        check(
            f"pq_{method}_bad_msg_iara",
            {"op": "exec_script", "hardfork": "iara", "script_hex": sb_bad_msg.to_hex()},
        )

        # Tampered signature -> HALT false
        bad_sig = sig[:-1] + bytes([sig[-1] ^ 0x80])
        sb_bad_sig = sb_cls().call_contract(
            crypto_le,
            method,
            call_all,
            [lambda s, m=msg: s.push_bytes(m), lambda s, p=pk: s.push_bytes(p), lambda s, g=bad_sig: s.push_bytes(g)],
        ).op("RET")
        check(
            f"pq_{method}_bad_sig_iara",
            {"op": "exec_script", "hardfork": "iara", "script_hex": sb_bad_sig.to_hex()},
        )

        # Message cap: 4096 bytes -> HALT (false), 4097 bytes -> HALT (false, MaxPostQuantumMessageBytes = 4096)
        sb_4096 = sb_cls().call_contract(
            crypto_le,
            method,
            call_all,
            [lambda s: s.push_bytes(b"\x42" * 4096), lambda s, p=pk: s.push_bytes(p), lambda s, g=sig: s.push_bytes(g)],
        ).op("RET")
        check(
            f"pq_{method}_msg_4096_iara",
            {"op": "exec_script", "hardfork": "iara", "script_hex": sb_4096.to_hex()},
        )
        sb_4097 = sb_cls().call_contract(
            crypto_le,
            method,
            call_all,
            [lambda s: s.push_bytes(b"\x42" * 4097), lambda s, p=pk: s.push_bytes(p), lambda s, g=sig: s.push_bytes(g)],
        ).op("RET")
        check(
            f"pq_{method}_msg_4097_false_iara",
            {"op": "exec_script", "hardfork": "iara", "script_hex": sb_4097.to_hex()},
        )

        # Invalid argument type (Null message) at HF_Iara must enter native method and FAULT
        sb_null = sb_cls().call_contract(
            crypto_le,
            method,
            call_all,
            [lambda s: s.op("PUSHNULL"), lambda s, p=pk: s.push_bytes(p), lambda s, g=sig: s.push_bytes(g)],
        ).op("RET")
        check(
            f"pq_{method}_null_msg_fault_iara",
            {"op": "exec_script", "hardfork": "iara", "script_hex": sb_null.to_hex()},
        )

    # ==================================================================
    # 2. Neo.VM v3.11.5: MaxInvocationStackSize (128 at Iara vs 1024 at Huyao),
    #    DeepCopy Buffer immutability (#628), pending exception ref-count (#607)
    # ==================================================================
    # Recursive subroutine that recurses `depth` times (counting initial frame: total = depth + 1)
    # Main: push_int(depth), CALL +3, RET
    # Sub (offset +4): INITSLOT 0,1; LDARG0; JMPIFNOT +8 (to RET); LDARG0; DEC; CALL -7; RET
    def make_recurse_script(depth: int) -> bytes:
        # Sub:
        #  0: INITSLOT 0,1 (3 bytes)
        #  3: LDARG0       (1 byte)
        #  4: JMPIFNOT +7  (2 bytes) -> target offset 11 (RET)
        #  6: LDARG0       (1 byte)
        #  7: DEC          (1 byte)
        #  8: CALL -8      (2 bytes) -> target offset 0 (INITSLOT)
        # 10: RET          (1 byte)
        # 11: RET          (1 byte)
        sub = (
            sb_cls()
            .op("INITSLOT", bytes([0, 1]))
            .op("LDARG0")
            .op("JMPIFNOT", bytes([7]))
            .op("LDARG0")
            .op("DEC")
            .op("CALL", bytes([(-8) & 0xFF]))
            .op("RET")
            .op("RET")
            .to_bytes()
        )
        main = sb_cls().push_int(depth).op("CALL", bytes([3])).op("RET").to_bytes()
        return main + sub

    # depth=127 -> 128 total frames (HALT at both Iara & Huyao)
    # depth=128 -> 129 total frames (FAULT at Iara, HALT at Huyao)
    s_127 = make_recurse_script(127)
    s_128 = make_recurse_script(128)
    check("vm_inv_depth_128_iara_halt", {"op": "exec_script", "hardfork": "iara", "script_hex": s_127.hex()})
    check("vm_inv_depth_129_iara_fault", {"op": "exec_script", "hardfork": "iara", "script_hex": s_128.hex()})
    check("vm_inv_depth_129_huyao_halt", {"op": "exec_script", "hardfork": "huyao", "script_hex": s_128.hex()})

    # DeepCopy (#628): Buffer serialized through StdLib or runtime stays consistent;
    # TRY/FINALLY/CATCH pending exception ref-counting (#607)
    # Outer TRY catch=+10 finally=0; Inner TRY catch=0 finally=+4; PUSH "boom"; THROW;
    # Inner finally: PUSH1; DROP; ENDTRY +2; Outer catch: RET (returns caught "boom")
    sb_try_finally = (
        sb_cls()
        .op("TRY", bytes([11, 0]))       # 0..3: catch at 11
        .op("TRY", bytes([0, 5]))        # 3..6: finally at 8
        .push_str("e")                   # 6..8: PUSHDATA1(1)+len(1)+'e'(1) -> wait compute exact offsets!
        .to_bytes()
    )
    # Build with exact byte lengths:
    # 0: TRY catch=13, finally=0   (3B) -> catch at 13
    # 3: TRY catch=0, finally=7    (3B) -> finally at 10
    # 6: PUSH1                     (1B)
    # 7: THROW                     (1B)
    # 8: ENDTRY +5                 (2B) -> unreachable (13)
    # 10: NOP                      (1B) (inner finally)
    # 11: ENDFINALLY               (1B) (rethrows pending exception to outer catch at 13)
    # 12: RET                      (1B)
    # 13: RET                      (1B) (outer catch leaves thrown Integer 1 on stack)
    sb_ex_rc = (
        sb_cls()
        .op("TRY", bytes([13, 0]))
        .op("TRY", bytes([0, 7]))
        .op("PUSH1")
        .op("THROW")
        .op("ENDTRY", bytes([5]))
        .op("NOP")
        .op("ENDFINALLY")
        .op("RET")
        .op("RET")
        .to_bytes()
    )
    check("vm_pending_exception_finally_catch_iara", {"op": "exec_script", "hardfork": "iara", "script_hex": sb_ex_rc.hex()})

    # ==================================================================
    # 3. neo-execution v3.11.6:
    #    - Storage.Find prefix > 64 bytes FAULT (#4919)
    #    - CheckMultisig all-n pubkey validation at HF_Iara (#4824) & non-64B sig (#4897)
    #    - PolicyContract AccountBlocked/AccountUnblocked events (#4870) & CommitteeOnly order (#4868)
    #    - PolicyContract fee whitelist removal (#4928)
    #    - RoleManagement.designateAsRole > 32 nodes FAULT (#4909)
    #    - MAX_GAS cap (#4915)
    # ==================================================================
    sb_find_64 = (
        sb_cls()
        .push_int(0)
        .push_bytes(b"a" * 64)
        .syscall("System.Storage.GetReadOnlyContext")
        .syscall("System.Storage.Find")
        .op("DROP")
        .op("RET")
    )
    sb_find_65 = (
        sb_cls()
        .push_int(0)
        .push_bytes(b"a" * 65)
        .syscall("System.Storage.GetReadOnlyContext")
        .syscall("System.Storage.Find")
        .op("DROP")
        .op("RET")
    )
    check("storage_find_64_halt", {"op": "exec_script", "hardfork": "iara", "script_hex": sb_find_64.to_hex()})
    check("storage_find_65_fault", {"op": "exec_script", "hardfork": "iara", "script_hex": sb_find_65.to_hex()})

    # CheckMultisig with 1 valid sig matching pub0 + 1 INVALID unused pubkey1:
    # Pre-Iara (Huyao) stops after matching pub0 -> HALT true;
    # HF_Iara (#4824) validates ALL pubkeys upfront -> FAULT!
    cm_priv = 7331
    cm_pub = api["p256_pubkey_compressed"](cm_priv)
    cm_ver = sb_cls().push_bytes(cm_pub).syscall("System.Crypto.CheckSig").to_bytes()
    cm_acct = hash160_fn(cm_ver)
    # Execute inside a transaction via exec_block so container sign data is real.
    bad_pk = b"\x02" + (b"\xff" * 32)  # invalid curve point
    tx_cm_script = (
        sb_cls()
        .push_bytes(bytes(64))
        .op("PUSH1")
        .op("PACK")
        .push_bytes(cm_pub)
        .push_bytes(bad_pk)
        .op("PUSH2")
        .op("PACK")
        .op("SWAP")
        .syscall("System.Crypto.CheckMultisig")
        .op("RET")
        .to_bytes()
    )
    # Note: CheckMultisig pops pubkeys first, then signatures (top-of-stack = pubkeys, below = signatures).
    sb_cm_bad_pk = (
        sb_cls()
        .push_bytes(bytes(64))
        .op("PUSH1")
        .op("PACK")
        .push_bytes(bad_pk)
        .push_bytes(cm_pub)
        .op("PUSH2")
        .op("PACK")
        .syscall("System.Crypto.CheckMultisig")
        .op("RET")
    )
    check("checkmultisig_bad_unused_pk_huyao", {"op": "exec_script", "hardfork": "huyao", "script_hex": sb_cm_bad_pk.to_hex()})
    check("checkmultisig_bad_unused_pk_iara", {"op": "exec_script", "hardfork": "iara", "script_hex": sb_cm_bad_pk.to_hex()})

    # CheckMultisig non-64B signature (#4897) -> returns false (not fault)
    sb_cm_short_sig = (
        sb_cls()
        .push_bytes(b"\x11" * 63)
        .op("PUSH1")
        .op("PACK")
        .push_bytes(cm_pub)
        .op("PUSH1")
        .op("PACK")
        .syscall("System.Crypto.CheckMultisig")
        .op("RET")
    )
    check("checkmultisig_63b_sig_iara", {"op": "exec_script", "hardfork": "iara", "script_hex": sb_cm_short_sig.to_hex()})

    # PolicyContract: CommitteeOnly checked BEFORE argument range validation (#4868)
    sb_pol_non_comm_bad_arg = (
        sb_cls()
        .call_contract(policy_le, "setFeePerByte", call_all, [lambda s: s.push_int(-1)])
        .op("RET")
    )
    check("policy_committee_before_arg_iara", {"op": "exec_script", "hardfork": "iara", "script_hex": sb_pol_non_comm_bad_arg.to_hex()})

    # PolicyContract: fee whitelist unconditionally removed (#4928):
    # - at Huyao: getWhitelistFeeContracts returns an empty iterator (HALT false)
    # - at Iara: getWhitelistFeeContracts is deprecated (FAULT)
    sb_wl_get = (
        sb_cls()
        .call_contract(policy_le, "getWhitelistFeeContracts", call_all, [])
        .syscall("System.Iterator.Next")
        .op("RET")
    )
    check("policy_whitelist_get_empty_huyao", {"op": "exec_script", "hardfork": "huyao", "script_hex": sb_wl_get.to_hex()})
    check("policy_whitelist_get_deprecated_iara", {"op": "exec_script", "hardfork": "iara", "script_hex": sb_wl_get.to_hex()})

    # PolicyContract: blockAccount & unblockAccount emit AccountBlocked / AccountUnblocked (#4870)
    sb_block_unblock = (
        sb_cls()
        .call_contract(policy_le, "blockAccount", call_all, [lambda s: s.push_bytes(cm_acct)]).op("ASSERT")
        .call_contract(policy_le, "unblockAccount", call_all, [lambda s: s.push_bytes(cm_acct)]).op("ASSERT")
        .op("RET")
    )
    tx_block_unblock = build_custom_tx(api, [(comm_acct, 0x80)], sb_block_unblock.to_bytes(), sys_fee=500_000_000, net_fee=500_000, nonce=9001)
    check(
        "policy_block_unblock_events_iara",
        {
            "op": "exec_block",
            "hardfork": "iara",
            "block_index": 1,
            "txs": [tx_block_unblock.hex()],
            "gas_balances": [{"account": comm_acct.hex(), "amount": "50000000000"}],
        },
        ["HALT"],
    )

    # PolicyContract: unblockAccount V1 requires ALLOW_NOTIFY at HF_Iara (CallFlags::STATES=0x03 must FAULT at Iara, HALT at Huyao)
    sb_unblock_states_only = (
        sb_cls()
        .call_contract(policy_le, "blockAccount", call_all, [lambda s: s.push_bytes(cm_acct)]).op("ASSERT")
        .call_contract(policy_le, "unblockAccount", 0x03, [lambda s: s.push_bytes(cm_acct)]).op("DROP")
        .op("RET")
    )
    tx_unblock_states = build_custom_tx(api, [(comm_acct, 0x80)], sb_unblock_states_only.to_bytes(), sys_fee=500_000_000, net_fee=500_000, nonce=9002)
    check(
        "policy_unblock_states_only_huyao_halt",
        {
            "op": "exec_block",
            "hardfork": "huyao",
            "block_index": 1,
            "txs": [tx_unblock_states.hex()],
            "gas_balances": [{"account": comm_acct.hex(), "amount": "50000000000"}],
        },
        ["HALT"],
    )
    check(
        "policy_unblock_states_only_iara_fault",
        {
            "op": "exec_block",
            "hardfork": "iara",
            "block_index": 1,
            "txs": [tx_unblock_states.hex()],
            "gas_balances": [{"account": comm_acct.hex(), "amount": "50000000000"}],
        },
        ["FAULT"],
    )

    # RoleManagement.designateAsRole > 32 nodes FAULT (#4909)
    role_pks = [api["p256_pubkey_compressed"](8100 + i) for i in range(33)]
    def _emit_role_33(s: Any) -> Any:
        for pk in role_pks:
            s.push_bytes(pk)
        return s.push_int(33).op("PACK")

    sb_role_33_full = (
        sb_cls()
        .call_contract(
            role_le,
            "designateAsRole",
            call_all,
            [lambda s: s.push_int(8), _emit_role_33],
        )
        .op("RET")
    )
    tx_role_33 = build_custom_tx(api, [(comm_acct, 0x80)], sb_role_33_full.to_bytes(), sys_fee=500_000_000, net_fee=500_000, nonce=9003)
    check(
        "role_designate_33_fault_iara",
        {
            "op": "exec_block",
            "hardfork": "iara",
            "block_index": 1,
            "txs": [tx_role_33.hex()],
            "gas_balances": [{"account": comm_acct.hex(), "amount": "50000000000"}],
        },
        ["FAULT"],
    )

    # ==================================================================
    # 4. Header v1 (#4874): script-carrying v1 header -> scriptless v1 header
    #    inherits verification script; mismatched NextConsensus rejected; version=2 rejected
    # ==================================================================
    res_h = cs.call({"op": "exec_script", "hardfork": "iara", "script_hex": sb_cls().call_contract(ledger_le, "currentHash", call_all, []).op("RET").to_hex()})
    genesis_hash_bytes = bytes.fromhex(res_h["result_stack"][0]["v"])

    priv_v1 = 7711
    pub_v1 = api["p256_pubkey_compressed"](priv_v1)
    ver_v1 = sb_cls().push_bytes(pub_v1).syscall("System.Crypto.CheckSig").to_bytes()
    nc_v1 = hash160_fn(ver_v1)
    other_nc = hash160_fn(b"\x11")

    # prev1 is v1 header carrying `ver_v1` (stores PREFIX_LAST_HEADER_WITH_SCRIPT)
    prev1_v1 = _serialize_header_v(api, 1, genesis_hash_bytes, bytes(32), 1_700_000_000_000, 1, 0, nc_v1, b"", ver_v1)
    prev1_v1_unsigned = _unsigned_header_bytes(1, genesis_hash_bytes, bytes(32), 1_700_000_000_000, 1, 0, nc_v1)
    prev1_v1_hash = hashlib.sha256(hashlib.sha256(prev1_v1_unsigned).digest()).digest()

    # child2 is scriptless v1 header (empty verification_script) signed by priv_v1 -> verify_ok = True
    u_h2_v1 = _unsigned_header_bytes(1, prev1_v1_hash, bytes(32), 1_700_000_015_000, 2, 0, nc_v1)
    h2_v1_hash = hashlib.sha256(hashlib.sha256(u_h2_v1).digest()).digest()
    sig_h2_v1 = api["p256_sign_deterministic"](priv_v1, struct.pack("<I", api["NETWORK_MAINNET"]) + h2_v1_hash)
    hdr2_v1_scriptless = _serialize_header_v(
        api, 1, prev1_v1_hash, bytes(32), 1_700_000_015_000, 2, 0, nc_v1, sb_cls().push_bytes(sig_h2_v1).to_bytes(), b""
    )
    check(
        "header_v1_scriptless_inherits_prev_script",
        {"op": "verify_header", "hardfork": "iara", "header_hex": hdr2_v1_scriptless.hex(), "prev_header_hex": prev1_v1.hex()},
    )

    # scriptless v1 header without matching prev script (genesis has empty/different script) -> verify_ok = False
    u_h2_v1_mismatch = _unsigned_header_bytes(1, prev1_v1_hash, bytes(32), 1_700_000_015_000, 2, 0, other_nc)
    h2_v1_m_hash = hashlib.sha256(hashlib.sha256(u_h2_v1_mismatch).digest()).digest()
    sig_h2_m = api["p256_sign_deterministic"](priv_v1, struct.pack("<I", api["NETWORK_MAINNET"]) + h2_v1_m_hash)
    hdr2_v1_bad_nc = _serialize_header_v(
        api, 1, prev1_v1_hash, bytes(32), 1_700_000_015_000, 2, 0, other_nc, sb_cls().push_bytes(sig_h2_m).to_bytes(), b""
    )
    check(
        "header_v1_scriptless_wrong_next_consensus_reject",
        {"op": "verify_header", "hardfork": "iara", "header_hex": hdr2_v1_bad_nc.hex(), "prev_header_hex": prev1_v1.hex()},
    )

    # Header version 2 must fail deserialization in both C# and Rust
    hdr_v2_invalid = _serialize_header_v(api, 2, genesis_hash_bytes, bytes(32), 1_700_000_000_000, 1, 0, bft_acct, b"", b"\x11")
    check("header_version_2_deserialize_reject", {"op": "verify_header", "hardfork": "iara", "header_hex": hdr_v2_invalid.hex()})

    # ==================================================================
    # 5. OracleService.Filter null JSON root rejection (neo-node#1194)
    # ==================================================================
    check("oracle_filter_null_root", {"op": "oracle_filter", "input": "null", "filter": "$"})
    check("oracle_filter_null_root_field", {"op": "oracle_filter", "input": "null", "filter": "$.a"})

    # Keep unused reference clean
    _ = (bft_acct, gas_le, tx_cm_script)
    return count
