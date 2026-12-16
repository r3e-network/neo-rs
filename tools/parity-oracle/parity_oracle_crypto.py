"""OracleContract + RoleManagement, CryptoLib, and StdLib edge-case differential suite."""

from __future__ import annotations

import json
import struct
from typing import Any

from parity_contracts import _build_signed_tx, _deploy_hash
from parity_extended import bft_and_committee_accounts, build_custom_tx, build_nef3_with_tokens


def _build_signed_oracle_tx(
    api: dict[str, Any],
    oracle_acct: bytes,
    oracle_ver: bytes,
    oracle_privs_sorted: list[int],
    script: bytes,
    attr_payload: bytes,
    sys_fee: int = 90_000_000,
    net_fee: int = 10_000_000,
    nonce: int = 1,
    valid_until: int = 100,
    scopes: int = 0x00,
) -> bytes:
    """Build a properly signed OracleResponse transaction with attribute 0x11."""
    import hashlib

    write_var_int = api["write_var_int"]
    write_var_bytes = api["write_var_bytes"]
    sb_cls = api["ScriptBuilder"]

    unsigned = bytearray([0])
    unsigned.extend(struct.pack("<IqqI", nonce, sys_fee, net_fee, valid_until))
    unsigned.extend(write_var_int(1))
    unsigned.extend(oracle_acct)
    unsigned.append(scopes)
    unsigned.extend(write_var_int(1))
    unsigned.append(0x11)  # OracleResponse
    unsigned.extend(attr_payload)
    unsigned.extend(write_var_bytes(script))

    tx_hash = hashlib.sha256(hashlib.sha256(bytes(unsigned)).digest()).digest()
    msg = struct.pack("<I", api["NETWORK_MAINNET"]) + tx_hash
    inv_sb = sb_cls()
    for priv in oracle_privs_sorted:
        sig = api["p256_sign_deterministic"](priv, msg)
        inv_sb.push_bytes(sig)
    inv = inv_sb.to_bytes()

    return bytes(unsigned) + write_var_int(1) + write_var_bytes(inv) + write_var_bytes(oracle_ver)


def suite_oracle_crypto_stdlib(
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

    cm_le = hashes["ContractManagement"]
    crypto_le = hashes["CryptoLib"]
    gas_le = hashes["GasToken"]
    oracle_le = hashes["OracleContract"]
    role_le = hashes["RoleManagement"]
    std_le = hashes["StdLib"]

    count = 0

    def check_script(name: str, req: dict[str, Any]) -> None:
        nonlocal count
        compare_case("oracle-crypto-stdlib", name, req, cs, rs, failures)
        count += 1

    def check_blocks(name: str, req: dict[str, Any], exp_states: list[list[str]] | None = None) -> None:
        nonlocal count
        compare_case("oracle-crypto-stdlib", name, req, cs, rs, failures, expected_tx_states=exp_states)
        count += 1

    # ==================================================================
    # 1. OracleContract + RoleManagement + OracleResponse Multi-Block Lifecycle
    # ==================================================================
    o1_priv, o2_priv = 9401, 9402
    o1_pub = api["p256_pubkey_compressed"](o1_priv)
    o2_pub = api["p256_pubkey_compressed"](o2_priv)
    oracle_pairs = sorted([(o1_pub, o1_priv), (o2_pub, o2_priv)], key=lambda x: x[0])
    # BFT threshold for 2 nodes: 2 - (2 - 1) // 3 = 2
    ov_sb = sb_cls().push_int(2)
    for pk, _ in oracle_pairs:
        ov_sb.push_bytes(pk)
    ov_sb.push_int(2).syscall("System.Crypto.CheckMultisig")
    oracle_ver = ov_sb.to_bytes()
    oracle_acct = hash160_fn(oracle_ver)
    oracle_privs = [p for _, p in oracle_pairs]

    # Callback contract OracleCbProbe:
    # - onOracleResponse(url, userData, code, result): stores code+url+result, notifies "OracleDone"
    # - req(url, filter, cb, ud, gas): forwards to OracleContract.request
    p_cb = (
        sb_cls()
        .op("INITSLOT", bytes([0, 4]))
        .op("LDARG2").push_str("last_code").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .op("LDARG3").push_str("last_res").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .op("LDARG3").op("LDARG2").op("LDARG1").op("LDARG0").op("PUSH4").op("PACK")
        .push_str("OracleDone").syscall("System.Runtime.Notify")
        .op("RET")
        .to_bytes()
    )
    off_req = len(p_cb)
    p_req = (
        sb_cls()
        .op("INITSLOT", bytes([0, 5]))
        .call_contract(
            oracle_le,
            "request",
            call_all,
            [
                lambda s: s.op("LDARG0"),
                lambda s: s.op("LDARG1"),
                lambda s: s.op("LDARG2"),
                lambda s: s.op("LDARG3"),
                lambda s: s.op("LDARG4"),
            ],
        )
        .op("DROP")
        .op("RET")
        .to_bytes()
    )
    probe_code = p_cb + p_req
    api.get("record_script", lambda _h: None)(probe_code.hex())
    probe_nef = build_nef3_with_tokens(api, probe_code, [])
    probe_hash = _deploy_hash(api, bft_acct, probe_nef, "OracleCbProbe")
    probe_manifest = json.dumps({
        "name": "OracleCbProbe",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [
                {
                    "name": "onOracleResponse",
                    "parameters": [
                        {"name": "url", "type": "String"},
                        {"name": "userData", "type": "Any"},
                        {"name": "code", "type": "Integer"},
                        {"name": "result", "type": "ByteArray"},
                    ],
                    "returntype": "Void",
                    "offset": 0,
                    "safe": False,
                },
                {
                    "name": "req",
                    "parameters": [
                        {"name": "url", "type": "String"},
                        {"name": "filter", "type": "String"},
                        {"name": "cb", "type": "String"},
                        {"name": "ud", "type": "Any"},
                        {"name": "gas", "type": "Integer"},
                    ],
                    "returntype": "Void",
                    "offset": off_req,
                    "safe": False,
                },
            ],
            "events": [
                {
                    "name": "OracleDone",
                    "parameters": [
                        {"name": "url", "type": "String"},
                        {"name": "userData", "type": "Any"},
                        {"name": "code", "type": "Integer"},
                        {"name": "result", "type": "ByteArray"},
                    ],
                }
            ],
        },
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": [],
        "extra": None,
    }, separators=(",", ":"))

    # Script checks Oracle/Role permissions & validation edges
    # Block 1: fund comm + oracle_acct, deploy OracleCbProbe, committee setPrice & designateAsRole(Oracle, [o1, o2])
    sb_b1 = (
        sb_cls()
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(comm_acct), lambda s: s.push_int(100_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(oracle_acct), lambda s: s.push_int(100_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(probe_nef), lambda s: s.push_str(probe_manifest)]).op("DROP")
        .call_contract(oracle_le, "setPrice", call_all, [lambda s: s.push_int(40_000_000)]).op("DROP")
        .call_contract(oracle_le, "getPrice", call_all, []).push_int(40_000_000).op("EQUAL").op("ASSERT")
        .call_contract(role_le, "designateAsRole", call_all, [lambda s: s.push_int(8), lambda s: s.push_bytes(o1_pub).push_bytes(o2_pub).op("PUSH2").op("PACK")]).op("DROP")
        .op("RET")
    )
    tx_b1 = build_custom_tx(api, [(bft_acct, 0x80), (comm_acct, 0x80)], sb_b1.to_bytes(), sys_fee=5_000_000_000, net_fee=500_000, nonce=3500)

    # Block 2:
    # - non-committee setPrice -> FAULT
    # - non-contract calling OracleContract.request -> FAULT
    # - finish() called directly outside OracleResponse -> FAULT
    # - bad callback "_bad" -> FAULT
    # - gasForResponse < 10_000_000 -> FAULT
    # - 4 valid requests (IDs 0, 1, 2, 3), mixing Null filter and non-null JSONPath filter
    tx_b2_set_price_fail = build_custom_tx(api, [(bft_acct, 0x01)], sb_cls().call_contract(oracle_le, "setPrice", call_all, [lambda s: s.push_int(10)]).op("RET").to_bytes(), sys_fee=50_000_000, nonce=3501)
    tx_b2_direct_req_fail = build_custom_tx(api, [(bft_acct, 0x01)], sb_cls().call_contract(oracle_le, "request", call_all, [lambda s: s.push_str("https://a.test"), lambda s: s.op("PUSHNULL"), lambda s: s.push_str("onOracleResponse"), lambda s: s.op("PUSHNULL"), lambda s: s.push_int(50_000_000)]).op("RET").to_bytes(), sys_fee=200_000_000, nonce=3502)
    tx_b2_finish_fail = build_custom_tx(api, [(bft_acct, 0x01)], sb_cls().call_contract(oracle_le, "finish", call_all, []).op("RET").to_bytes(), sys_fee=50_000_000, nonce=3503)
    tx_b2_bad_cb = build_custom_tx(api, [(bft_acct, 0x01)], sb_cls().call_contract(probe_hash, "req", call_all, [lambda s: s.push_str("https://a.test"), lambda s: s.op("PUSHNULL"), lambda s: s.push_str("_bad"), lambda s: s.op("PUSHNULL"), lambda s: s.push_int(50_000_000)]).op("RET").to_bytes(), sys_fee=200_000_000, nonce=3504)
    tx_b2_low_gas = build_custom_tx(api, [(bft_acct, 0x01)], sb_cls().call_contract(probe_hash, "req", call_all, [lambda s: s.push_str("https://a.test"), lambda s: s.op("PUSHNULL"), lambda s: s.push_str("onOracleResponse"), lambda s: s.op("PUSHNULL"), lambda s: s.push_int(9_999_999)]).op("RET").to_bytes(), sys_fee=200_000_000, nonce=3505)

    sb_b2_valid_reqs = (
        sb_cls()
        .call_contract(role_le, "getDesignatedByRole", call_all, [lambda s: s.push_int(8), lambda s: s.push_int(2)]).op("SIZE").push_int(2).op("EQUAL").op("ASSERT")
        .call_contract(probe_hash, "req", call_all, [lambda s: s.push_str("https://api.neo.org/0"), lambda s: s.op("PUSHNULL"), lambda s: s.push_str("onOracleResponse"), lambda s: s.push_int(100), lambda s: s.push_int(100_000_000)]).op("DROP")
        .call_contract(probe_hash, "req", call_all, [lambda s: s.push_str("https://api.neo.org/1"), lambda s: s.push_str("$.v"), lambda s: s.push_str("onOracleResponse"), lambda s: s.push_str("ud1"), lambda s: s.push_int(120_000_000)]).op("DROP")
        .call_contract(probe_hash, "req", call_all, [lambda s: s.push_str("https://api.neo.org/2"), lambda s: s.push_str(""), lambda s: s.push_str("onOracleResponse"), lambda s: s.op("PUSHT"), lambda s: s.push_int(140_000_000)]).op("DROP")
        .call_contract(probe_hash, "req", call_all, [lambda s: s.push_str("https://api.neo.org/3"), lambda s: s.op("PUSHNULL"), lambda s: s.push_str("onOracleResponse"), lambda s: s.push_bytes(b"\xaa\xbb"), lambda s: s.push_int(160_000_000)]).op("DROP")
        .op("RET")
    )
    tx_b2_valid_reqs = build_custom_tx(api, [(bft_acct, 0x01)], sb_b2_valid_reqs.to_bytes(), sys_fee=1_500_000_000, nonce=3506)

    # Block 3: fulfill IDs 0 (Success 0x00), 1 (NotFound 0x14), 2 (Timeout 0x16), 3 (Error 0xff)
    oracle_fixed_script = (
        sb_cls().op("NEWARRAY0").push_int(call_all).push_str("finish").push_bytes(oracle_le).syscall("System.Contract.Call").to_bytes()
    )
    api.get("record_native", lambda _c, _m: None)(oracle_le, "finish")

    tx_resp_0 = _build_signed_oracle_tx(api, oracle_acct, oracle_ver, oracle_privs, oracle_fixed_script, struct.pack("<QB", 0, 0x00) + api["write_var_bytes"](b'{"v":7}'), sys_fee=100_000_000, nonce=3510)
    tx_resp_1 = _build_signed_oracle_tx(api, oracle_acct, oracle_ver, oracle_privs, oracle_fixed_script, struct.pack("<QB", 1, 0x14) + api["write_var_bytes"](b""), sys_fee=120_000_000, nonce=3511)
    tx_resp_2 = _build_signed_oracle_tx(api, oracle_acct, oracle_ver, oracle_privs, oracle_fixed_script, struct.pack("<QB", 2, 0x16) + api["write_var_bytes"](b""), sys_fee=140_000_000, nonce=3512)
    tx_resp_3 = _build_signed_oracle_tx(api, oracle_acct, oracle_ver, oracle_privs, oracle_fixed_script, struct.pack("<QB", 3, 0xFF) + api["write_var_bytes"](b""), sys_fee=160_000_000, nonce=3513)

    # Block 4: re-running finish for already-consumed ID 0 inside a block -> FAULT
    tx_resp_dup = _build_signed_oracle_tx(api, oracle_acct, oracle_ver, oracle_privs, oracle_fixed_script, struct.pack("<QB", 0, 0x00) + api["write_var_bytes"](b"dup"), sys_fee=100_000_000, nonce=3514)

    check_blocks(
        "oracle_multi_response_lifecycle",
        {
            "op": "exec_blocks",
            "hardfork": "huyao",
            "mode": "single",
            "blocks": [
                {"txs": [tx_b1.hex()]},
                {"txs": [
                    tx_b2_set_price_fail.hex(),
                    tx_b2_direct_req_fail.hex(),
                    tx_b2_finish_fail.hex(),
                    tx_b2_bad_cb.hex(),
                    tx_b2_low_gas.hex(),
                    tx_b2_valid_reqs.hex(),
                ]},
                {"txs": [tx_resp_0.hex(), tx_resp_1.hex(), tx_resp_2.hex(), tx_resp_3.hex()]},
                {"txs": [tx_resp_dup.hex()]},
            ],
            "gas_balances": [{"account": bft_acct.hex(), "amount": "500000000000"}],
        },
        exp_states=[
            ["HALT"],
            ["FAULT", "FAULT", "FAULT", "FAULT", "FAULT", "HALT"],
            ["HALT", "HALT", "HALT", "HALT"],
            ["FAULT"],
        ],
    )

    # Also test same Oracle multi-response sequence in batch mode (verifies StateRoot & final storage)
    check_blocks(
        "oracle_multi_response_lifecycle_batch",
        {
            "op": "exec_blocks",
            "hardfork": "huyao",
            "mode": "batch",
            "blocks": [
                {"txs": [tx_b1.hex()]},
                {"txs": [tx_b2_valid_reqs.hex()]},
                {"txs": [tx_resp_0.hex(), tx_resp_1.hex(), tx_resp_2.hex(), tx_resp_3.hex()]},
            ],
            "gas_balances": [{"account": bft_acct.hex(), "amount": "500000000000"}],
        },
    )

    # ==================================================================
    # 2. CryptoLib Edge-Case Differential Matrix
    # ==================================================================
    ec_msg = b"neo-v3113-crypto-msg"
    ec_pub_r1 = api["p256_pubkey_compressed"](12345)
    ec_sig_r1 = api["p256_sign_deterministic"](12345, ec_msg)
    # Also uncompressed pubkey (0x04 || x || y) test in C#/Rust
    bad_sig_63 = b"\x01" * 63
    bad_sig_65 = b"\x01" * 65
    bad_pub_32 = b"\x02" * 32

    # Fixed secp256k1 generator key k=1:
    # G = 02 79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798
    k1_g = bytes.fromhex("0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798")

    # RFC 8032 Ed25519 official test vector 1 (secret=0x9d61...a6b, empty msg b"")
    ed_pub = bytes.fromhex("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a")
    ed_sig = bytes.fromhex(
        "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155"
        "5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"
    )

    # Recoverable secp256k1 known vector (65-byte & 64-byte compact recovery):
    # Sign message hash H = sha256(b"neo") with k=1 and deterministic r=G.x =>
    # Wait: test malformed/boundary inputs AND valid RFC/deterministic signature checks cleanly!
    crypto_cases: list[tuple[str, str, list[Any]]] = [
        ("sha256_empty", "sha256", [lambda s: s.push_bytes(b"")]),
        ("sha256_abc", "sha256", [lambda s: s.push_bytes(b"abc")]),
        ("ripemd160_empty", "ripemd160", [lambda s: s.push_bytes(b"")]),
        ("ripemd160_abc", "ripemd160", [lambda s: s.push_bytes(b"abc")]),
        ("keccak256_empty", "keccak256", [lambda s: s.push_bytes(b"")]),
        ("keccak256_abc", "keccak256", [lambda s: s.push_bytes(b"abc")]),
        ("murmur32_empty_0", "murmur32", [lambda s: s.push_bytes(b""), lambda s: s.push_int(0)]),
        ("murmur32_tail3_neg1", "murmur32", [lambda s: s.push_bytes(b"1234567"), lambda s: s.push_int(-1)]),
        ("murmur32_i32_min", "murmur32", [lambda s: s.push_bytes(b"neo-n3"), lambda s: s.push_int(-(1 << 31))]),
        ("ecdsa_r1_sha256_valid", "verifyWithECDsa", [lambda s: s.push_bytes(ec_msg), lambda s: s.push_bytes(ec_pub_r1), lambda s: s.push_bytes(ec_sig_r1), lambda s: s.push_int(23)]),
        ("ecdsa_r1_sha256_wrong_msg", "verifyWithECDsa", [lambda s: s.push_bytes(b"wrong"), lambda s: s.push_bytes(ec_pub_r1), lambda s: s.push_bytes(ec_sig_r1), lambda s: s.push_int(23)]),
        ("ecdsa_k1_sha256_false", "verifyWithECDsa", [lambda s: s.push_bytes(ec_msg), lambda s: s.push_bytes(k1_g), lambda s: s.push_bytes(b"\x01" * 64), lambda s: s.push_int(22)]),
        ("ecdsa_r1_keccak256_false", "verifyWithECDsa", [lambda s: s.push_bytes(ec_msg), lambda s: s.push_bytes(ec_pub_r1), lambda s: s.push_bytes(ec_sig_r1), lambda s: s.push_int(123)]),
        ("ecdsa_k1_keccak256_false", "verifyWithECDsa", [lambda s: s.push_bytes(ec_msg), lambda s: s.push_bytes(k1_g), lambda s: s.push_bytes(b"\x02" * 64), lambda s: s.push_int(122)]),
        ("ecdsa_sig63_fault", "verifyWithECDsa", [lambda s: s.push_bytes(ec_msg), lambda s: s.push_bytes(ec_pub_r1), lambda s: s.push_bytes(bad_sig_63), lambda s: s.push_int(23)]),
        ("ecdsa_sig65_fault", "verifyWithECDsa", [lambda s: s.push_bytes(ec_msg), lambda s: s.push_bytes(ec_pub_r1), lambda s: s.push_bytes(bad_sig_65), lambda s: s.push_int(23)]),
        ("ecdsa_pub32_fault", "verifyWithECDsa", [lambda s: s.push_bytes(ec_msg), lambda s: s.push_bytes(bad_pub_32), lambda s: s.push_bytes(ec_sig_r1), lambda s: s.push_int(23)]),
        ("ecdsa_curve_invalid", "verifyWithECDsa", [lambda s: s.push_bytes(ec_msg), lambda s: s.push_bytes(ec_pub_r1), lambda s: s.push_bytes(ec_sig_r1), lambda s: s.push_int(99)]),
        ("ecdsa_curve_overflow", "verifyWithECDsa", [lambda s: s.push_bytes(ec_msg), lambda s: s.push_bytes(ec_pub_r1), lambda s: s.push_bytes(ec_sig_r1), lambda s: s.push_int(300)]),
        ("ed25519_valid_empty", "verifyWithEd25519", [lambda s: s.push_bytes(b""), lambda s: s.push_bytes(ed_pub), lambda s: s.push_bytes(ed_sig)]),
        ("ed25519_wrong_msg", "verifyWithEd25519", [lambda s: s.push_bytes(b"x"), lambda s: s.push_bytes(ed_pub), lambda s: s.push_bytes(ed_sig)]),
        ("ed25519_bad_pub_len", "verifyWithEd25519", [lambda s: s.push_bytes(b""), lambda s: s.push_bytes(b"\x01" * 31), lambda s: s.push_bytes(ed_sig)]),
        ("ed25519_bad_sig_len", "verifyWithEd25519", [lambda s: s.push_bytes(b""), lambda s: s.push_bytes(ed_pub), lambda s: s.push_bytes(b"\x01" * 63)]),
        ("recover_k1_zeros", "recoverSecp256K1", [lambda s: s.push_bytes(b"\x00" * 32), lambda s: s.push_bytes(b"\x00" * 65)]),
        ("recover_k1_65_v27", "recoverSecp256K1", [lambda s: s.push_bytes(b"\x11" * 32), lambda s: s.push_bytes((b"\x01" * 64) + b"\x1b")]),
        ("recover_k1_65_v29_bad", "recoverSecp256K1", [lambda s: s.push_bytes(b"\x11" * 32), lambda s: s.push_bytes((b"\x01" * 64) + b"\x1d")]),
        ("recover_k1_short_hash", "recoverSecp256K1", [lambda s: s.push_bytes(b"\x11" * 31), lambda s: s.push_bytes(b"\x01" * 65)]),
    ]
    for cname, method, args in crypto_cases:
        sb = sb_cls().call_contract(crypto_le, method, call_all, args).op("RET")
        api.get("record_script", lambda _h: None)(sb.to_hex())
        api.get("record_native", lambda _c, _m: None)(crypto_le, method)
        check_script(f"crypto_{cname}", {"op": "exec_script", "hardfork": "huyao", "script_hex": sb.to_hex()})

    # BLS12-381 G1/G2 generators + arithmetic + pairing bilinearity
    # Zcash / IETF BLS12-381 compressed G1 and G2 generators:
    g1_gen = bytes.fromhex(
        "97f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac58"
        "6c55e83ff97a1aeffb3af00adb22c6bb"
    )
    g2_gen = bytes.fromhex(
        "93e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049"
        "334cf11213945d57e5ac7d055d042b7e024aa2b2f08f0a91260805272dc51051"
        "c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8"
    )
    g1_inf = bytes([0xC0]) + bytes(47)
    sb_bls = (
        sb_cls()
        .op("INITSLOT", bytes([6, 0]))
        .call_contract(crypto_le, "bls12381Deserialize", call_all, [lambda s: s.push_bytes(g1_gen)]).op("STLOC0")  # P
        .call_contract(crypto_le, "bls12381Deserialize", call_all, [lambda s: s.push_bytes(g2_gen)]).op("STLOC1")  # Q
        .call_contract(crypto_le, "bls12381Mul", call_all, [lambda s: s.op("LDLOC0"), lambda s: s.push_int(2), lambda s: s.op("PUSHF")]).op("STLOC2")  # 2P
        .call_contract(crypto_le, "bls12381Mul", call_all, [lambda s: s.op("LDLOC1"), lambda s: s.push_int(2), lambda s: s.op("PUSHF")]).op("STLOC3")  # 2Q
        .call_contract(crypto_le, "bls12381Pairing", call_all, [lambda s: s.op("LDLOC2"), lambda s: s.op("LDLOC1")]).op("STLOC4")  # e(2P, Q)
        .call_contract(crypto_le, "bls12381Pairing", call_all, [lambda s: s.op("LDLOC0"), lambda s: s.op("LDLOC3")]).op("STLOC5")  # e(P, 2Q)
        .call_contract(crypto_le, "bls12381Equal", call_all, [lambda s: s.op("LDLOC4"), lambda s: s.op("LDLOC5")]).op("ASSERT")
        # P + (-P) == inf
        .call_contract(crypto_le, "bls12381Mul", call_all, [lambda s: s.op("LDLOC0"), lambda s: s.push_int(1), lambda s: s.op("PUSHT")])
        .op("LDLOC0")
        .call_contract(crypto_le, "bls12381Add", call_all, [])
        .call_contract(crypto_le, "bls12381Serialize", call_all, [])
        .push_bytes(g1_inf)
        .op("EQUAL")
        .op("ASSERT")
        .call_contract(crypto_le, "bls12381Serialize", call_all, [lambda s: s.op("LDLOC2")])
        .op("RET")
    )
    api.get("record_script", lambda _h: None)(sb_bls.to_hex())
    check_script("crypto_bls12381_gen_bilinearity_and_neg", {"op": "exec_script", "hardfork": "huyao", "script_hex": sb_bls.to_hex()})

    sb_bls_bad = sb_cls().call_contract(crypto_le, "bls12381Deserialize", call_all, [lambda s: s.push_bytes(b"\x80" + (b"\xff" * 47))]).op("RET")
    check_script("crypto_bls12381_bad_point", {"op": "exec_script", "hardfork": "huyao", "script_hex": sb_bls_bad.to_hex()})

    # ==================================================================
    # 3. StdLib Edge-Case Differential Matrix
    # ==================================================================
    stdlib_cases: list[tuple[str, Any]] = [
        ("ser_int_bounds", sb_cls().call_contract(std_le, "serialize", call_all, [lambda s: s.push_int(0).push_int(-1).push_int((1 << 63) - 1).push_int(-(1 << 63)).push_int(1 << 100).op("PUSH5").op("PACK")]).op("RET")),
        ("deser_truncated", sb_cls().call_contract(std_le, "deserialize", call_all, [lambda s: s.push_bytes(b"\x21\x04\x01\x02")]).op("RET")),
        ("deser_roundtrip_map", sb_cls().op("NEWMAP").op("DUP").push_str("k").push_int(42).op("SETITEM").call_contract(std_le, "serialize", call_all, []).call_contract(std_le, "deserialize", call_all, []).op("RET")),
        ("json_ser_nested", sb_cls().op("NEWMAP").op("DUP").push_str("a").push_int(-123).op("SETITEM").op("DUP").push_str("b").op("PUSHNULL").op("SETITEM").call_contract(std_le, "jsonSerialize", call_all, []).op("RET")),
        ("json_deser_escapes", sb_cls().call_contract(std_le, "jsonDeserialize", call_all, [lambda s: s.push_str('{"u":"\\u0041\\n\\\\\\"","z":-0,"e":1e5,"arr":[true,false,null]}')]).op("RET")),
        ("json_deser_bad_syntax", sb_cls().call_contract(std_le, "jsonDeserialize", call_all, [lambda s: s.push_str('[1,]')]).op("RET")),
        ("json_deser_trailing", sb_cls().call_contract(std_le, "jsonDeserialize", call_all, [lambda s: s.push_str('{} []')]).op("RET")),
        ("b64_leading_zero_roundtrip", sb_cls().call_contract(std_le, "base64Encode", call_all, [lambda s: s.push_bytes(b"\x00\x01\xfe\xff")]).call_contract(std_le, "base64Decode", call_all, []).op("RET")),
        ("b64_unpadded_decode", sb_cls().call_contract(std_le, "base64Decode", call_all, [lambda s: s.push_str("YQ")]).op("RET")),
        ("b64_invalid_char", sb_cls().call_contract(std_le, "base64Decode", call_all, [lambda s: s.push_str("@@==")]).op("RET")),
        ("b64url_roundtrip", sb_cls().call_contract(std_le, "base64UrlEncode", call_all, [lambda s: s.push_bytes(b"\xff\xef\xfe\x00")]).call_contract(std_le, "base64UrlDecode", call_all, []).op("RET")),
        ("b58_leading_zeros", sb_cls().call_contract(std_le, "base58Encode", call_all, [lambda s: s.push_bytes(b"\x00\x00\x00neo")]).call_contract(std_le, "base58Decode", call_all, []).op("RET")),
        ("b58_invalid_char", sb_cls().call_contract(std_le, "base58Decode", call_all, [lambda s: s.push_str("0OIl")]).op("RET")),
        ("b58chk_bad_checksum", sb_cls().call_contract(std_le, "base58CheckDecode", call_all, [lambda s: s.push_str("3QJmnh")]).op("RET")),
        ("itoa_neg_base10_hex", sb_cls().call_contract(std_le, "itoa", call_all, [lambda s: s.push_int(0), lambda s: s.push_int(16)]).call_contract(std_le, "itoa", call_all, [lambda s: s.push_int(-(1 << 63)), lambda s: s.push_int(10)]).op("PUSH2").op("PACK").op("RET")),
        ("itoa_bad_base", sb_cls().call_contract(std_le, "itoa", call_all, [lambda s: s.push_int(5), lambda s: s.push_int(2)]).op("RET")),
        ("atoi_edges", sb_cls().call_contract(std_le, "atoi", call_all, [lambda s: s.push_str("+42"), lambda s: s.push_int(10)]).call_contract(std_le, "atoi", call_all, [lambda s: s.push_str("ff"), lambda s: s.push_int(16)]).op("PUSH2").op("PACK").op("RET")),
        ("atoi_empty_fault", sb_cls().call_contract(std_le, "atoi", call_all, [lambda s: s.push_str(""), lambda s: s.push_int(10)]).op("RET")),
        ("memcmp_diff_len", sb_cls().call_contract(std_le, "memoryCompare", call_all, [lambda s: s.push_bytes(b"ab"), lambda s: s.push_bytes(b"abc")]).op("RET")),
        ("memsearch_backward", sb_cls().call_contract(std_le, "memorySearch", call_all, [lambda s: s.push_bytes(b"ababa"), lambda s: s.push_bytes(b"ba"), lambda s: s.push_int(4), lambda s: s.op("PUSHT")]).op("RET")),
        ("memsearch_oob_fault", sb_cls().call_contract(std_le, "memorySearch", call_all, [lambda s: s.push_bytes(b"ab"), lambda s: s.push_bytes(b"a"), lambda s: s.push_int(5), lambda s: s.op("PUSHF")]).op("RET")),
        ("split_keep_empty", sb_cls().call_contract(std_le, "stringSplit", call_all, [lambda s: s.push_str(",a,,b,"), lambda s: s.push_str(","), lambda s: s.op("PUSHF")]).op("RET")),
        ("split_empty_sep", sb_cls().call_contract(std_le, "stringSplit", call_all, [lambda s: s.push_str("abc"), lambda s: s.push_str(""), lambda s: s.op("PUSHF")]).op("RET")),
        ("strlen_astral_cluster", sb_cls().call_contract(std_le, "strLen", call_all, [lambda s: s.push_str("A😀👨\u200d👩\u200d👧中")]).op("RET")),
    ]
    for sname, sb in stdlib_cases:
        api.get("record_script", lambda _h: None)(sb.to_hex())
        check_script(f"stdlib_{sname}", {"op": "exec_script", "hardfork": "huyao", "script_hex": sb.to_hex()})

    return count
