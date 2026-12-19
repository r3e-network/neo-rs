"""P2P wire-frame and dBFT consensus-message codec differential (C# v3.11.3 vs neo-rs).

Seeds are well-formed encodings of every P2P command payload and every dBFT
message type (including LZ4-compressed frames). Each seed is compared as-is and
after structure-agnostic mutations (bit flips, truncation, extension, byte
insertion/deletion, varint length tampering, flag flips). Both oracles report
acceptance plus the canonical re-serialization of the decoded object.
"""

from __future__ import annotations

import struct
from typing import Any

LAST_STRICTER: dict[str, int] = {}

CMD = {
    "version": 0x00, "verack": 0x01, "getaddr": 0x10, "addr": 0x11, "ping": 0x18, "pong": 0x19,
    "getheaders": 0x20, "headers": 0x21, "getblocks": 0x24, "mempool": 0x25, "inv": 0x27,
    "getdata": 0x28, "getblockbyindex": 0x29, "notfound": 0x2A, "transaction": 0x2B, "block": 0x2C,
    "extensible": 0x2E, "reject": 0x2F, "filterload": 0x30, "filteradd": 0x31, "filterclear": 0x32,
    "merkleblock": 0x38, "alert": 0x40,
}


def lz4_literal_block(data: bytes) -> bytes:
    """Valid LZ4 block containing a single literal-only sequence."""
    n = len(data)
    out = bytearray()
    if n < 15:
        out.append(n << 4)
    else:
        out.append(0xF0)
        rem = n - 15
        while rem >= 255:
            out.append(255)
            rem -= 255
        out.append(rem)
    out += data
    return bytes(out)


def neo_compress(data: bytes) -> bytes:
    """Neo `CompressLz4` framing: int32 LE uncompressed length + LZ4 block."""
    return struct.pack("<i", len(data)) + lz4_literal_block(data)


def frame(api: dict[str, Any], cmd: int, payload: bytes, flags: int = 0) -> bytes:
    return bytes([flags, cmd]) + api["write_var_bytes"](payload)


def _caps(api: dict[str, Any], caps: list[bytes]) -> bytes:
    return api["write_var_int"](len(caps)) + b"".join(caps)


def build_seeds(api: dict[str, Any], hashes: dict[str, bytes]) -> tuple[list[tuple[str, bytes]], list[tuple[str, bytes]]]:
    from parity_extended import build_custom_tx, serialize_header, bft_and_committee_accounts

    wv = api["write_var_bytes"]
    wi = api["write_var_int"]
    sb_cls = api["ScriptBuilder"]
    op = api["OP"]
    h32 = bytes(range(32))
    tcp = bytes([0x01]) + struct.pack("<H", 10333)
    ws = bytes([0x02]) + struct.pack("<H", 10334)
    full = bytes([0x10]) + struct.pack("<I", 1234)
    arch = bytes([0x11, 0x00])
    nocomp = bytes([0x03, 0x00])
    unknown = bytes([0xF0]) + wv(b"ext")

    version = struct.pack("<IIII", 860_833_102, 0, 1_700_000_000, 42) + wv(b"/Neo:3.11.3/") + _caps(api, [tcp, full])
    version_all = struct.pack("<IIII", 860_833_102, 0, 1_700_000_000, 42) + wv(b"/neo-rs/") + _caps(api, [tcp, ws, full, arch, nocomp, unknown])
    version_dup = struct.pack("<IIII", 860_833_102, 0, 1, 1) + wv(b"x") + _caps(api, [tcp, tcp])
    addr_entry = struct.pack("<I", 1_700_000_000) + bytes(10) + b"\xff\xff" + bytes([127, 0, 0, 1]) + _caps(api, [tcp])
    addr = wi(2) + addr_entry + addr_entry
    ping = struct.pack("<III", 100, 1_700_000_000, 7)
    get_blocks = h32 + struct.pack("<h", 500)
    get_blocks_neg = h32 + struct.pack("<h", -1)
    by_index = struct.pack("<Ih", 10, 500)
    by_index_neg1 = struct.pack("<Ih", 10, -1)
    by_index_zero = struct.pack("<Ih", 10, 0)
    inv_tx = bytes([0x2B]) + wi(2) + h32 + bytes(32)
    inv_block = bytes([0x2C]) + wi(1) + h32
    inv_ext = bytes([0x2E]) + wi(1) + h32
    inv_bad_type = bytes([0x99]) + wi(1) + h32
    bft, _ = bft_and_committee_accounts(sb_cls, api["hash160"])
    hdr = serialize_header(api, h32, bytes(32), 1_700_000_000_000, 5, 0, bft, b"", bytes([op["PUSHT"]]))
    headers = wi(2) + hdr + hdr
    tx = build_custom_tx(api, [(bft, 0x01)], bytes([op["RET"]]), nonce=77)
    import hashlib
    tx_hash = hashlib.sha256(hashlib.sha256(tx[:-4]).digest()).digest()  # 1 witness: count(1)+inv(1)+ver(2)
    hdr_merkle_ok = serialize_header(api, h32, tx_hash, 1_700_000_000_000, 5, 0, bft, b"", bytes([op["PUSHT"]]))
    block_ok = hdr_merkle_ok + wi(1) + tx
    block_bad_merkle = hdr + wi(1) + tx
    block_dup_tx = hdr + wi(2) + tx + tx
    filter_load = wv(bytes(64)) + bytes([10]) + struct.pack("<I", 9)
    filter_load_k51 = wv(bytes(8)) + bytes([51]) + struct.pack("<I", 9)
    filter_add = wv(bytes(32))
    merkle = hdr + wi(3) + wi(2) + h32 + bytes(32) + wv(b"\x05")
    ver = bytes([op["PUSHT"]])
    sender = api["hash160"](ver)
    dbft_commit = bytes([0x30]) + struct.pack("<I", 5) + bytes([1, 0]) + bytes(64)
    ext = wv(b"dBFT") + struct.pack("<II", 0, 100) + sender + wv(dbft_commit) + bytes([1]) + wv(b"") + wv(ver)
    ext_bad_range = wv(b"dBFT") + struct.pack("<II", 100, 100) + sender + wv(b"") + bytes([1]) + wv(b"") + wv(ver)
    ext_bad_sender = wv(b"dBFT") + struct.pack("<II", 0, 100) + bytes(20) + wv(b"") + bytes([1]) + wv(b"") + wv(ver)

    p2p: list[tuple[str, bytes]] = [
        ("version", frame(api, CMD["version"], version)),
        ("version_all_caps", frame(api, CMD["version"], version_all)),
        ("version_dup_caps", frame(api, CMD["version"], version_dup)),
        ("verack", frame(api, CMD["verack"], b"")),
        ("verack_with_payload", frame(api, CMD["verack"], b"\x01")),
        ("getaddr", frame(api, CMD["getaddr"], b"")),
        ("mempool", frame(api, CMD["mempool"], b"")),
        ("filterclear", frame(api, CMD["filterclear"], b"")),
        ("addr", frame(api, CMD["addr"], addr)),
        ("ping", frame(api, CMD["ping"], ping)),
        ("pong", frame(api, CMD["pong"], ping)),
        ("getblocks", frame(api, CMD["getblocks"], get_blocks)),
        ("getblocks_neg", frame(api, CMD["getblocks"], get_blocks_neg)),
        ("getheaders", frame(api, CMD["getheaders"], by_index)),
        ("getheaders_neg1", frame(api, CMD["getheaders"], by_index_neg1)),
        ("getblockbyindex", frame(api, CMD["getblockbyindex"], by_index)),
        ("getblockbyindex_zero", frame(api, CMD["getblockbyindex"], by_index_zero)),
        ("inv_tx", frame(api, CMD["inv"], inv_tx)),
        ("inv_block", frame(api, CMD["inv"], inv_block)),
        ("inv_ext", frame(api, CMD["inv"], inv_ext)),
        ("inv_bad_type", frame(api, CMD["inv"], inv_bad_type)),
        ("getdata", frame(api, CMD["getdata"], inv_tx)),
        ("notfound", frame(api, CMD["notfound"], inv_block)),
        ("headers", frame(api, CMD["headers"], headers)),
        ("transaction", frame(api, CMD["transaction"], tx)),
        ("block_ok", frame(api, CMD["block"], block_ok)),
        ("block_bad_merkle", frame(api, CMD["block"], block_bad_merkle)),
        ("block_dup_tx", frame(api, CMD["block"], block_dup_tx)),
        ("extensible", frame(api, CMD["extensible"], ext)),
        ("extensible_bad_range", frame(api, CMD["extensible"], ext_bad_range)),
        ("extensible_bad_sender", frame(api, CMD["extensible"], ext_bad_sender)),
        ("filterload", frame(api, CMD["filterload"], filter_load)),
        ("filterload_k51", frame(api, CMD["filterload"], filter_load_k51)),
        ("filteradd", frame(api, CMD["filteradd"], filter_add)),
        ("merkleblock", frame(api, CMD["merkleblock"], merkle)),
        ("reject", frame(api, CMD["reject"], b"abc")),
        ("alert", frame(api, CMD["alert"], b"abc")),
        ("unknown_cmd", frame(api, 0x77, b"xyz")),
        ("unknown_flags", frame(api, CMD["ping"], ping, flags=0x80)),
        ("compressed_block", frame(api, CMD["block"], neo_compress(block_ok), flags=1)),
        ("compressed_tx", frame(api, CMD["transaction"], neo_compress(tx), flags=1)),
        ("compressed_headers", frame(api, CMD["headers"], neo_compress(headers), flags=1)),
        ("compressed_ping", frame(api, CMD["ping"], neo_compress(ping), flags=1)),
        ("compressed_bad_len", frame(api, CMD["ping"], struct.pack("<i", 999) + lz4_literal_block(ping), flags=1)),
        ("compressed_huge_len", frame(api, CMD["transaction"], struct.pack("<i", 2_000_000) + lz4_literal_block(tx), flags=1)),
        ("compressed_empty", frame(api, CMD["ping"], b"", flags=1)),
        ("empty_frame", b""),
        ("short_frame", b"\x00"),
        ("trailing_after_frame", frame(api, CMD["ping"], ping) + b"\x00\x01"),
        ("ping_trailing_payload", frame(api, CMD["ping"], ping + b"\x00")),
    ]

    def dbft(t: int, body: bytes, bi: int = 5, vi: int = 1, vn: int = 0) -> bytes:
        return bytes([t]) + struct.pack("<I", bi) + bytes([vi, vn]) + body

    prep_req_body = struct.pack("<I", 0) + h32 + struct.pack("<QQ", 1_700_000_000_000, 99) + wi(2) + h32 + bytes(32)
    prep_req_dup = struct.pack("<I", 0) + h32 + struct.pack("<QQ", 1, 2) + wi(2) + h32 + h32
    cv_body = struct.pack("<Q", 1_700_000_000_000) + bytes([0x00]) + wi(0)
    cv_rejected = struct.pack("<Q", 1_700_000_000_000) + bytes([0x04]) + wi(1) + h32
    cv_bad_reason = struct.pack("<Q", 1) + bytes([0x77]) + wi(0)
    cv_no_hashes = struct.pack("<Q", 1) + bytes([0x00])
    inv_sig = sb_cls().push_bytes(bytes(64)).to_bytes()
    cvc = bytes([2, 0]) + struct.pack("<Q", 5) + wv(inv_sig)
    prc = bytes([3]) + wv(inv_sig)
    cmc = bytes([0, 4]) + bytes(64) + wv(inv_sig)
    embedded_prep = dbft(0x20, prep_req_body, vi=0)
    rec_with_req = wi(1) + cvc + b"\x01" + embedded_prep + wi(1) + prc + wi(1) + cmc
    rec_with_hash = wi(0) + b"\x00" + wi(32) + h32 + wi(1) + prc + wi(0)
    rec_no_hash = wi(0) + b"\x00" + wi(0) + wi(0) + wi(0)
    rec_dup_cv = wi(2) + cvc + cvc + b"\x00" + wi(0) + wi(0) + wi(0)
    rec_bad_vi = wi(1) + bytes([9, 0]) + struct.pack("<Q", 5) + wv(b"") + b"\x00" + wi(0) + wi(0) + wi(0)
    many_hashes = struct.pack("<I", 0) + h32 + struct.pack("<QQ", 1, 2) + wi(600) + b"".join(i.to_bytes(32, "little") for i in range(600))

    dbft_seeds: list[tuple[str, bytes]] = [
        ("changeview", dbft(0x00, cv_body)),
        ("changeview_rejected_hashes", dbft(0x00, cv_rejected)),
        ("changeview_bad_reason", dbft(0x00, cv_bad_reason)),
        ("changeview_no_hashes_field", dbft(0x00, cv_no_hashes)),
        ("prepare_request", dbft(0x20, prep_req_body, vi=0)),
        ("prepare_request_dup_hashes", dbft(0x20, prep_req_dup, vi=0)),
        ("prepare_request_600_hashes", dbft(0x20, many_hashes, vi=0)),
        ("prepare_response", dbft(0x21, h32)),
        ("prepare_response_trailing", dbft(0x21, h32 + b"\x00")),
        ("commit", dbft(0x30, bytes(64))),
        ("commit_trailing", dbft(0x30, bytes(65))),
        ("commit_short", dbft(0x30, bytes(63))),
        ("recovery_request", dbft(0x40, struct.pack("<Q", 7))),
        ("recovery_request_trailing", dbft(0x40, struct.pack("<Q", 7) + b"\x00")),
        ("recovery_with_request", dbft(0x41, rec_with_req)),
        ("recovery_with_hash", dbft(0x41, rec_with_hash)),
        ("recovery_no_hash", dbft(0x41, rec_no_hash)),
        ("recovery_dup_changeview", dbft(0x41, rec_dup_cv)),
        ("recovery_bad_validator_index", dbft(0x41, rec_bad_vi)),
        ("validator_index_out_of_range", dbft(0x21, h32, vi=7)),
        ("unknown_type", dbft(0x99, b"")),
        ("empty", b""),
        ("header_only_short", bytes([0x21, 0, 0])),
    ]
    return p2p, dbft_seeds


def mutate(rng: Any, data: bytes) -> bytes:
    if not data:
        return bytes([rng.getrandbits(8) for _ in range(rng.randint(1, 8))])
    b = bytearray(data)
    for _ in range(rng.randint(1, 3)):
        kind = rng.randint(0, 6)
        if kind == 0 and b:
            i = rng.randrange(len(b))
            b[i] ^= 1 << rng.randrange(8)
        elif kind == 1 and len(b) > 1:
            del b[rng.randrange(len(b)):]
        elif kind == 2:
            b += bytes(rng.getrandbits(8) for _ in range(rng.randint(1, 4)))
        elif kind == 3 and b:
            b.insert(rng.randrange(len(b)), rng.getrandbits(8))
        elif kind == 4 and len(b) > 1:
            del b[rng.randrange(len(b))]
        elif kind == 5 and b:
            i = rng.randrange(len(b))
            b[i] = rng.choice([0x00, 0x01, 0x20, 0x40, 0x7F, 0x80, 0xFD, 0xFE, 0xFF])
        elif b:
            i = rng.randrange(len(b))
            b[i] = rng.getrandbits(8)
    return bytes(b)


def suite_codec(api: dict[str, Any], cs: Any, rs: Any, hashes: dict[str, bytes], failures: list[dict[str, Any]],
                rng: Any, mutations_per_seed: int) -> int:
    compare_case = api["compare_case"]
    p2p, dbft = build_seeds(api, hashes)
    total = 0

    def dbft_view(res: dict[str, Any]) -> dict[str, Any]:
        # A node acts on a consensus message only if it decodes AND passes Verify.
        if "harness_error" in res:
            return res
        accepted = bool(res.get("ok")) and bool(res.get("verify"))
        if not accepted:
            return {"accepted": False}
        view = {k: res[k] for k in ("type", "block_index", "validator_index", "view_number")} | {"accepted": True}
        if view["type"] == 0x41:
            # RecoveryMessage entries live in dictionaries: C# re-serializes them in
            # wire insertion order, neo-rs sorted by validator index. Compare the
            # exact decoded structured fields (each map sorted by validator_index)
            # rather than sorting raw bytes.
            view["recovery"] = res.get("recovery")
        else:
            view["canonical_hex"] = res["canonical_hex"]
        return view

    def compare_dbft(name: str, req: dict[str, Any]) -> None:
        api.get("record_script", lambda _h: None)  # keep API shape
        c, r = cs.call(req), rs.call(req)
        diff = api["first_diff"](dbft_view(c), dbft_view(r))
        if diff is not None:
            failures.append({"suite": "codec", "name": name, "request": req, "diff": diff, "csharp": c, "rust": r})

    def frame_payload_len(msg: bytes) -> int | None:
        if len(msg) < 3:
            return None
        b = msg[2]
        if b < 0xFD:
            return b
        width = {0xFD: 2, 0xFE: 4, 0xFF: 8}[b]
        return int.from_bytes(msg[3:3 + width], "little") if len(msg) >= 3 + width else None

    payloadless = {CMD["verack"], CMD["getaddr"], CMD["mempool"], CMD["filterclear"]}
    compressible = {CMD[c] for c in ("block", "extensible", "transaction", "headers", "addr", "merkleblock", "filterload", "filteradd")}

    def rust_stricter_category(msg: bytes, c: dict[str, Any], r: dict[str, Any]) -> str | None:
        """Exact pinned frame-level DoS hardening where C# v3.11.3 accepts malformed wire frames.

        Verified against `Neo/Network/P2P/Message.cs`:
        1. `empty_payload_null_object`: `DecompressPayload()` returns early on 0-length payloads
           leaving `Payload = null` even for commands that require a payload.
        2. `payload_on_payloadless_command`: `CreateSerializable` ignores non-empty bytes on
           `Verack`/`GetAddr`/`Mempool`/`FilterClear`.
        3. `compression_on_non_compressible_command`: `Message.Create` only compresses the 8
           `ShallICompress` commands, but `DecompressPayload` forgets to enforce that allowlist.
        4. `trailing_bytes_inside_payload`: `AsSerializable` does not check full consumption;
           only allowed when C#'s re-serialized payload is strictly shorter than the wire payload
           (for uncompressed frames) or the frame is compressed.
        Anything outside these exact structural conditions fails the suite.
        """
        if not (c.get("ok") and not r.get("ok")):
            return None
        if len(msg) < 3:
            return None
        flags, cmd, plen = msg[0], msg[1], frame_payload_len(msg)
        if plen is None:
            return None
        err = str(r.get("error"))
        c_payload_hex = c.get("payload_hex") or ""
        c_payload_len = len(c_payload_hex) // 2
        if plen == 0 and cmd not in payloadless and c_payload_len == 0 and err == "io error: format error":
            return "empty_payload_null_object"
        if cmd in payloadless and plen > 0 and c_payload_len == 0 and "does not carry a payload" in err:
            return "payload_on_payloadless_command"
        if (flags & 1) != 0 and cmd not in compressible and "compression flag set for non-compressible command" in err:
            return "compression_on_non_compressible_command"
        if err == "invalid message: trailing bytes present after payload deserialization":
            if (flags & 1) != 0 or c_payload_len < plen:
                return "trailing_bytes_inside_payload"
        return None

    stricter: dict[str, int] = {}
    global LAST_STRICTER
    LAST_STRICTER = stricter

    def compare_p2p(name: str, msg: bytes) -> None:
        req = {"op": "p2p_decode", "msg_hex": msg.hex()}
        c, r = cs.call(req), rs.call(req)
        cat = rust_stricter_category(msg, c, r)
        if cat is not None:
            stricter[cat] = stricter.get(cat, 0) + 1
            return
        before = len(failures)
        diff = api["first_diff"]({k: v for k, v in c.items() if k != "error"} | {"ok": c.get("ok")},
                                 {k: v for k, v in r.items() if k != "error"} | {"ok": r.get("ok")})
        if diff is not None and len(failures) == before:
            failures.append({"suite": "codec", "name": name, "request": req, "diff": diff, "csharp": c, "rust": r})
    for name, msg in p2p:
        compare_p2p(f"p2p_{name}", msg)
        total += 1
        for k in range(mutations_per_seed):
            compare_p2p(f"p2p_{name}_mut{k}", mutate(rng, msg))
            total += 1
    for name, data in dbft:
        for vc in (4, 7):
            compare_dbft(f"dbft_{name}_v{vc}", {"op": "dbft_decode", "data_hex": data.hex(), "validators_count": vc})
            total += 1
        for k in range(mutations_per_seed):
            compare_dbft(f"dbft_{name}_mut{k}", {"op": "dbft_decode", "data_hex": mutate(rng, data).hex(), "validators_count": 7})
            total += 1
    return total
