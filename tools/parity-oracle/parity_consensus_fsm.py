"""Dynamic dBFT 2.0 consensus FSM differential suite (C# DBFTPlugin v3.11.3 vs neo-rs neo-consensus)."""

from __future__ import annotations

import hashlib
import struct
from typing import Any

from parity_extended import build_custom_tx


def _dsha256(data: bytes) -> bytes:
    return hashlib.sha256(hashlib.sha256(data).digest()).digest()


def _sha256(data: bytes) -> bytes:
    return hashlib.sha256(data).digest()


def _make_validators(api: dict[str, Any], count: int = 7) -> tuple[list[int], list[bytes], list[bytes], list[bytes], list[str]]:
    sb_cls = api["ScriptBuilder"]
    entries = []
    for i in range(count):
        raw_priv = bytes([i + 1]) * 32
        p = int.from_bytes(raw_priv, "big")
        pk = api["p256_pubkey_compressed"](p)
        ver = sb_cls().push_bytes(pk).syscall("System.Crypto.CheckSig").to_bytes()
        acct = api["hash160"](ver)
        entries.append((pk, p, ver, acct, raw_priv.hex()))
    # Match Neo C# ECPoint.CompareTo order: X coordinate bytes then Y parity.
    entries.sort(key=lambda e: (e[0][1:], e[0][0]))
    return (
        [e[1] for e in entries],
        [e[0] for e in entries],
        [e[2] for e in entries],
        [e[3] for e in entries],
        [e[4] for e in entries],
    )


def _sign_extensible(
    api: dict[str, Any],
    priv: int,
    ver: bytes,
    acct: bytes,
    block_index: int,
    data: bytes,
) -> tuple[bytes, bytes]:
    """Build a signed ExtensiblePayload (category 'dBFT') and return (full_wire_bytes, unsigned_hash_le)."""
    wv = api["write_var_bytes"]
    wi = api["write_var_int"]
    sb_cls = api["ScriptBuilder"]
    unsigned = wv(b"dBFT") + struct.pack("<II", 0, block_index) + acct + wv(data)
    ext_hash = _sha256(unsigned)
    sign_data = struct.pack("<I", api["NETWORK_MAINNET"]) + ext_hash
    sig = api["p256_sign_deterministic"](priv, sign_data)
    inv = sb_cls().push_bytes(sig).to_bytes()
    full = unsigned + bytes([1]) + wv(inv) + wv(ver)
    return full, ext_hash


def _consensus_body(msg_type: int, block_index: int, validator_index: int, view_number: int, body: bytes) -> bytes:
    return bytes([msg_type]) + struct.pack("<I", block_index) + bytes([validator_index, view_number]) + body


def _make_prepare_request(
    api: dict[str, Any],
    priv: int,
    ver: bytes,
    acct: bytes,
    block_index: int,
    validator_index: int,
    view_number: int,
    prev_hash_le: bytes,
    timestamp: int,
    nonce: int = 42,
    tx_hashes: list[bytes] | None = None,
) -> tuple[bytes, bytes, bytes, bytes]:
    tx_hashes = tx_hashes or []
    wi = api["write_var_int"]
    body = (
        struct.pack("<I", 0)
        + prev_hash_le
        + struct.pack("<QQ", timestamp, nonce)
        + wi(len(tx_hashes))
        + b"".join(tx_hashes)
    )
    data = _consensus_body(0x20, block_index, validator_index, view_number, body)
    wire, prep_hash = _sign_extensible(api, priv, ver, acct, block_index, data)
    return wire, prep_hash, data, wire


def _make_prepare_response(
    api: dict[str, Any],
    priv: int,
    ver: bytes,
    acct: bytes,
    block_index: int,
    validator_index: int,
    view_number: int,
    prep_hash_le: bytes,
) -> tuple[bytes, bytes]:
    data = _consensus_body(0x21, block_index, validator_index, view_number, prep_hash_le)
    return _sign_extensible(api, priv, ver, acct, block_index, data)


def _make_change_view(
    api: dict[str, Any],
    priv: int,
    ver: bytes,
    acct: bytes,
    block_index: int,
    validator_index: int,
    view_number: int,
    timestamp: int,
    reason: int = 0x00,
) -> tuple[bytes, bytes]:
    body = struct.pack("<Q", timestamp) + bytes([reason]) + api["write_var_int"](0)
    data = _consensus_body(0x00, block_index, validator_index, view_number, body)
    return _sign_extensible(api, priv, ver, acct, block_index, data)


def _make_commit(
    api: dict[str, Any],
    priv: int,
    ver: bytes,
    acct: bytes,
    block_index: int,
    validator_index: int,
    view_number: int,
    block_hash_le: bytes,
) -> tuple[bytes, bytes]:
    sign_data = struct.pack("<I", api["NETWORK_MAINNET"]) + block_hash_le
    sig = api["p256_sign_deterministic"](priv, sign_data)
    data = _consensus_body(0x30, block_index, validator_index, view_number, sig)
    return _sign_extensible(api, priv, ver, acct, block_index, data)


def _make_recovery_request(
    api: dict[str, Any],
    priv: int,
    ver: bytes,
    acct: bytes,
    block_index: int,
    validator_index: int,
    view_number: int,
    timestamp: int,
) -> tuple[bytes, bytes]:
    data = _consensus_body(0x40, block_index, validator_index, view_number, struct.pack("<Q", timestamp))
    return _sign_extensible(api, priv, ver, acct, block_index, data)


def _make_recovery_message(
    api: dict[str, Any],
    priv: int,
    ver: bytes,
    acct: bytes,
    block_index: int,
    validator_index: int,
    view_number: int,
    cv_compacts: list[bytes],
    prep_req_data: bytes | None,
    prep_hash_le: bytes | None,
    prep_compacts: list[bytes],
    commit_compacts: list[bytes],
) -> tuple[bytes, bytes]:
    wi = api["write_var_int"]
    wv = api["write_var_bytes"]
    body = bytearray(wi(len(cv_compacts)) + b"".join(cv_compacts))
    if prep_req_data is not None:
        body.append(1)
        body.extend(prep_req_data)
    else:
        body.append(0)
        if prep_hash_le is not None:
            body.extend(wv(prep_hash_le))
        else:
            body.extend(wi(0))
    body.extend(wi(len(prep_compacts)) + b"".join(prep_compacts))
    body.extend(wi(len(commit_compacts)) + b"".join(commit_compacts))
    data = _consensus_body(0x41, block_index, validator_index, view_number, bytes(body))
    return _sign_extensible(api, priv, ver, acct, block_index, data)


def _compute_header_hash(
    version: int,
    prev_hash_le: bytes,
    merkle_root_le: bytes,
    timestamp: int,
    nonce: int,
    index: int,
    primary_index: int,
    next_consensus_le: bytes,
) -> bytes:
    header = struct.pack("<I", version) + prev_hash_le + merkle_root_le + struct.pack("<QQIB", timestamp, nonce, index, primary_index) + next_consensus_le
    return _sha256(header)


def _bft_address(api: dict[str, Any], pubs: list[bytes]) -> bytes:
    n = len(pubs)
    m = n - (n - 1) // 3
    sb = api["ScriptBuilder"]().push_int(m)
    for pk in sorted(pubs, key=lambda p: (p[1:], p[0])):
        sb.push_bytes(pk)
    sb.push_int(n).syscall("System.Crypto.CheckMultisig")
    return api["hash160"](sb.to_bytes())


def suite_consensus_fsm(
    api: dict[str, Any],
    cs: Any,
    rs: Any,
    hashes: dict[str, bytes],
    failures: list[dict[str, Any]],
) -> int:
    privs, pubs, vers, accts, priv_hexes = _make_validators(api, 7)
    next_cons = _bft_address(api, pubs)
    start_ts = 1_700_000_015_000
    prop_ts = 1_700_000_016_000

    # Query genesis hash using rpc_batch with identical validator set? Even simpler: derive genesis hash
    # by querying a trivial 0-step consensus_fsm? Actually both C# and Rust build genesis from StandbyCommittee!
    # Wait: genesis block hash depends on StandbyCommittee -> query via consensus_fsm with 0 blocks isn't returning prev_hash,
    # so let's query block 0 header hash via C# BuildSettings? Wait: rpc_batch uses MAINNET_COMMITTEE_HEX,
    # NOT our 7 keys! So let's return `prev_hash` in a tiny probe inside `consensus_fsm` OR compute genesis hash locally:
    # Genesis = Version=0, PrevHash=0, MerkleRoot=0, Time=1468595301000, Nonce=2083236893, Index=0, PrimaryIndex=0, NextConsensus=next_cons.
    genesis_hash_le = _compute_header_hash(0, bytes(32), bytes(32), 1468595301000, 2083236893, 0, 0, next_cons)
    # Block 1 has index=1, view=0 -> primary = (1 - 0) % 7 = 1.
    # Choose our local node as backup index=2!
    my_idx = 2
    b1_hash_le = _compute_header_hash(0, genesis_hash_le, bytes(32), prop_ts, 42, 1, 1, next_cons)

    def run_scenario(name: str, steps: list[dict[str, Any]], blocks: list[dict[str, Any]] | None = None, node_idx: int = my_idx) -> None:
        req = {
            "op": "consensus_fsm",
            "hardfork": "huyao",
            "my_index": node_idx,
            "start_timestamp": start_ts,
            "validator_privkeys_hex": priv_hexes,
            "blocks": blocks or [],
            "steps": steps,
        }
        c = cs.call(req)
        r = rs.call(req)
        diff = api["first_diff"](c, r)
        if diff is not None:
            failures.append({
                "suite": "consensus-fsm",
                "name": name,
                "diff": diff,
                "csharp": c,
                "rust": r,
            })

    total = 0

    # 1. View 0 normal round: primary(1) proposes, backups(0,3,4) prepare -> M=5 -> local(2) commits -> M=5 commits -> BlockCommitted
    pr1, pr1_hash, pr1_data, _ = _make_prepare_request(api, privs[1], vers[1], accts[1], 1, 1, 0, genesis_hash_le, prop_ts, 42)
    p0, _ = _make_prepare_response(api, privs[0], vers[0], accts[0], 1, 0, 0, pr1_hash)
    p3, _ = _make_prepare_response(api, privs[3], vers[3], accts[3], 1, 3, 0, pr1_hash)
    p4, _ = _make_prepare_response(api, privs[4], vers[4], accts[4], 1, 4, 0, pr1_hash)
    c0, _ = _make_commit(api, privs[0], vers[0], accts[0], 1, 0, 0, b1_hash_le)
    c1, _ = _make_commit(api, privs[1], vers[1], accts[1], 1, 1, 0, b1_hash_le)
    c3, _ = _make_commit(api, privs[3], vers[3], accts[3], 1, 3, 0, b1_hash_le)
    c4, _ = _make_commit(api, privs[4], vers[4], accts[4], 1, 4, 0, b1_hash_le)
    run_scenario("view0_normal_commit", [
        {"action": "message", "payload_hex": pr1.hex()},
        {"action": "message", "payload_hex": p0.hex()},
        {"action": "message", "payload_hex": p3.hex()},
        {"action": "message", "payload_hex": p4.hex()},
        {"action": "message", "payload_hex": c0.hex()},
        {"action": "message", "payload_hex": c1.hex()},
        {"action": "message", "payload_hex": c3.hex()},
        {"action": "message", "payload_hex": c4.hex()},
    ])
    total += 1

    # 2. Out-of-order PrepareResponse & Commit BEFORE PrepareRequest
    run_scenario("out_of_order_prep_and_commit_before_request", [
        {"action": "message", "payload_hex": p0.hex()},
        {"action": "message", "payload_hex": p3.hex()},
        {"action": "message", "payload_hex": c0.hex()},
        {"action": "message", "payload_hex": c1.hex()},
        {"action": "message", "payload_hex": pr1.hex()},
        {"action": "message", "payload_hex": p4.hex()},
        {"action": "message", "payload_hex": c3.hex()},
        {"action": "message", "payload_hex": c4.hex()},
    ])
    total += 1

    # 3. Timeout View 0 -> 1 -> 2 and view skip via M=5 ChangeView(2)
    # Note: neo-consensus uses strict `>` (`now > start + 30_000`), so fire at `start_ts + 30_001`.
    cv_v1 = [_make_change_view(api, privs[i], vers[i], accts[i], 1, i, 0, start_ts + 30_001, 0)[0] for i in range(7)]
    cv_v2 = [_make_change_view(api, privs[i], vers[i], accts[i], 1, i, 1, start_ts + 90_001, 0)[0] for i in range(7)]
    run_scenario("timeout_view_change_and_skip", [
        {"action": "timer", "timestamp": start_ts + 30_001},
        {"action": "message", "payload_hex": cv_v1[0].hex()},
        {"action": "message", "payload_hex": cv_v1[1].hex()},
        {"action": "message", "payload_hex": cv_v1[3].hex()},
        {"action": "message", "payload_hex": cv_v1[4].hex()},  # M=5 reached -> view 1, primary=0
        {"action": "message", "payload_hex": cv_v2[0].hex()},
        {"action": "message", "payload_hex": cv_v2[1].hex()},
        {"action": "message", "payload_hex": cv_v2[3].hex()},
        {"action": "message", "payload_hex": cv_v2[4].hex()},
        {"action": "message", "payload_hex": cv_v2[5].hex()},  # M=5 -> view 2, primary=6
    ])
    total += 1

    # 4. RecoveryMessage with embedded PrepareRequest + partial PrepareResponses + partial Commits
    sb_cls = api["ScriptBuilder"]
    wv = api["write_var_bytes"]
    def _inv(priv: int, data: bytes) -> bytes:
        sd = struct.pack("<I", api["NETWORK_MAINNET"]) + _sha256(data)
        return sb_cls().push_bytes(api["p256_sign_deterministic"](priv, sd)).to_bytes()

    pr1_inv = _inv(privs[1], wv(b"dBFT") + struct.pack("<II", 0, 1) + accts[1] + wv(pr1_data))
    p0_body = _consensus_body(0x21, 1, 0, 0, pr1_hash)
    p3_body = _consensus_body(0x21, 1, 3, 0, pr1_hash)
    p0_inv = _inv(privs[0], wv(b"dBFT") + struct.pack("<II", 0, 1) + accts[0] + wv(p0_body))
    p3_inv = _inv(privs[3], wv(b"dBFT") + struct.pack("<II", 0, 1) + accts[3] + wv(p3_body))
    c0_sig = api["p256_sign_deterministic"](privs[0], struct.pack("<I", api["NETWORK_MAINNET"]) + b1_hash_le)
    c0_body = _consensus_body(0x30, 1, 0, 0, c0_sig)
    c0_inv = _inv(privs[0], wv(b"dBFT") + struct.pack("<II", 0, 1) + accts[0] + wv(c0_body))

    rec_full, _ = _make_recovery_message(
        api, privs[0], vers[0], accts[0], 1, 0, 0,
        [],
        pr1_data,
        None,
        [bytes([1]) + wv(pr1_inv), bytes([0]) + wv(p0_inv), bytes([3]) + wv(p3_inv)],
        [bytes([0, 0]) + c0_sig + wv(c0_inv)],
    )
    run_scenario("recovery_message_with_embedded_request", [
        {"action": "message", "payload_hex": rec_full.hex()},
        {"action": "message", "payload_hex": p4.hex()},
    ])
    total += 1

    # 5. RecoveryMessage WITHOUT PrepareRequest (PreparationHash only) + ChangeView recovery
    rec_hash_only, _ = _make_recovery_message(
        api, privs[0], vers[0], accts[0], 1, 0, 0,
        [],
        None,
        pr1_hash,
        [bytes([0]) + wv(p0_inv), bytes([3]) + wv(p3_inv)],
        [],
    )
    run_scenario("recovery_message_hash_only", [
        {"action": "message", "payload_hex": rec_hash_only.hex()},
        {"action": "message", "payload_hex": pr1.hex()},
    ])
    total += 1

    # 6. Primary equivocation (> f=2 conflicting PrepareResponses BEFORE PrepareRequest)
    # Documented F05 Byzantine-primary hardening:
    # - Steps 0..2 (pre-proposal conflicting responses) match C# verbatim.
    # - On step 3 (PrepareRequest arrives proving > f conflicting votes), C# v3.11.3
    #   ReconcilePreProposalPayloads silently purges and signs PrepareResponse, whereas
    #   neo-rs F05 explicitly requests ChangeView(new_view=1, BlockRejectedByPolicy).
    evil_hash = bytes([0xEE] * 32)
    ep0, _ = _make_prepare_response(api, privs[0], vers[0], accts[0], 1, 0, 0, evil_hash)
    ep3, _ = _make_prepare_response(api, privs[3], vers[3], accts[3], 1, 3, 0, evil_hash)
    ep4, _ = _make_prepare_response(api, privs[4], vers[4], accts[4], 1, 4, 0, evil_hash)
    eq_req = {
        "op": "consensus_fsm",
        "hardfork": "huyao",
        "my_index": my_idx,
        "start_timestamp": start_ts,
        "validator_privkeys_hex": priv_hexes,
        "blocks": [],
        "steps": [
            {"action": "message", "payload_hex": ep0.hex()},
            {"action": "message", "payload_hex": ep3.hex()},
            {"action": "message", "payload_hex": ep4.hex()},
            {"action": "message", "payload_hex": pr1.hex()},
        ],
    }
    eq_c = cs.call(eq_req)
    eq_r = rs.call(eq_req)
    eq_diff = api["first_diff"](eq_c.get("steps", [])[:3], eq_r.get("steps", [])[:3])
    c3 = eq_c.get("steps", [{}, {}, {}, {}])[3] if len(eq_c.get("steps", [])) == 4 else {}
    r3 = eq_r.get("steps", [{}, {}, {}, {}])[3] if len(eq_r.get("steps", [])) == 4 else {}
    if (
        eq_diff is not None
        or c3.get("view_changing") is not False
        or c3.get("emitted_types") != ["PrepareResponse"]
        or r3.get("view_changing") is not True
        or r3.get("emitted_change_views") != [{"new_view_number": 1, "reason": "BlockRejectedByPolicy"}]
    ):
        failures.append({
            "suite": "consensus-fsm",
            "name": "primary_equivocation_purged_gt_f",
            "diff": eq_diff or f"unexpected equivocation hardening response: c3={c3} r3={r3}",
            "csharp": eq_c,
            "rust": eq_r,
        })
    total += 1

    # 7. Committee rotation boundary across block 21 (21 empty blocks persisted -> start consensus for block 22)
    # Wait: with 21 blocks persisted, height=21, block 22 has index=22 -> primary=(22-0)%7=1
    empty_blocks = [{"timestamp": 1_700_000_000_000 + (h * 15_000), "txs": []} for h in range(1, 22)]
    run_scenario("committee_rotation_block_21_boundary", [
        {"action": "snapshot"},
    ], blocks=empty_blocks)
    total += 1

    return total
