#!/usr/bin/env python3
"""
Systematic C# Neo v3.11.6 vs neo-rs differential parity suite & seeded fuzzer.

Spawns persistent NDJSON workers for both C# (Neo 3.11.6 / Neo.VM 3.11.5) and
neo-rs (neo-parity-oracle), runs systematic consensus/state/codec/execution
suites, writes full failure details to tools/parity-oracle/last_report.json,
and exits non-zero if any divergence is observed.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import random
import struct
import subprocess
import sys
import tempfile
import time
from contextlib import ExitStack, closing
from pathlib import Path
from typing import Any

import parity_extended
import parity_codec
import parity_consensus_fsm
import parity_rpc
import parity_state
import parity_mempool
import parity_negative
import parity_contracts
import parity_governance
import parity_oracle_crypto
import parity_oracle_filter
import parity_plugins_rpc
import parity_reentrancy
import parity_stm
import parity_v3116

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
CSHARP_DLL = HERE / "csharp-oracle" / "bin" / "Release" / "net10.0" / "csharp-oracle.dll"
RUST_EXE_DEBUG = ROOT / "target" / "debug" / ("neo-parity-oracle.exe" if os.name == "nt" else "neo-parity-oracle")
RUST_EXE_RELEASE = ROOT / "target" / "release" / ("neo-parity-oracle.exe" if os.name == "nt" else "neo-parity-oracle")
RUST_EXE = RUST_EXE_DEBUG
REPORT_PATH = HERE / "last_report.json"

ALL_HARDFORKS = [
    "pre_aspidochelone",
    "aspidochelone",
    "basilisk",
    "cockatrice",
    "domovoi",
    "echidna",
    "faun",
    "gorgon",
    "huyao",
    "iara",
]

# The 196 opcode values are shared by Neo.VM 3.11.3 and 3.11.5.
OP = {name: byte for name, byte, _, _ in parity_extended.NEO_VM_OPCODES_V3113}

_EXECUTED_SCRIPTS: set[str] = set()
_CALLED_NATIVES: dict[str, set[str]] = {}
_NATIVE_HASH_TO_NAME: dict[bytes, str] = {}
_EXTENDED_API_STATE: dict[str, Any] = {}


def record_script(script_hex: str) -> None:
    if script_hex:
        _EXECUTED_SCRIPTS.add(script_hex)


def record_native(contract_le: bytes, method: str) -> None:
    cname = _NATIVE_HASH_TO_NAME.get(contract_le)
    if cname:
        _CALLED_NATIVES.setdefault(cname, set()).add(method)


def _read_var_int(raw: bytes, pos: int) -> tuple[int, int]:
    fb = raw[pos]
    pos += 1
    if fb == 0xFD:
        return struct.unpack_from("<H", raw, pos)[0], pos + 2
    if fb == 0xFE:
        return struct.unpack_from("<I", raw, pos)[0], pos + 4
    if fb == 0xFF:
        return struct.unpack_from("<Q", raw, pos)[0], pos + 8
    return fb, pos


def _extract_tx_script_hex(tx_hex: str) -> str | None:
    try:
        raw = bytes.fromhex(tx_hex)
        # version(1) + nonce(4) + sys_fee(8) + net_fee(8) + valid_until(4) = 25 bytes
        pos = 25
        scount, pos = _read_var_int(raw, pos)
        for _ in range(scount):
            pos += 20  # account
            scopes = raw[pos]
            pos += 1
            if scopes & 0x10:  # AllowedContracts
                cnt, pos = _read_var_int(raw, pos)
                pos += cnt * 20
            if scopes & 0x20:  # AllowedGroups
                cnt, pos = _read_var_int(raw, pos)
                pos += cnt * 33
            if scopes & 0x40:  # WitnessRules (skip only needed if present; fallback clean)
                return None
        acount, pos = _read_var_int(raw, pos)
        for _ in range(acount):
            atype = raw[pos]
            pos += 1
            if atype == 0x01:  # HighPriority
                pass
            elif atype == 0x11:  # OracleResponse: id(8) + code(1) + result(varbytes)
                pos += 9
                rlen, pos = _read_var_int(raw, pos)
                pos += rlen
            elif atype == 0x20:  # NotValidBefore
                pos += 4
            elif atype == 0x21:  # Conflicts
                pos += 32
            elif atype == 0x22:  # NotaryAssisted
                pos += 1
            else:
                return None
        slen, pos = _read_var_int(raw, pos)
        return raw[pos : pos + slen].hex()
    except Exception:
        return None


def record_tx_scripts(txs_hex: list[str]) -> None:
    for tx_h in txs_hex:
        sh = _extract_tx_script_hex(tx_h)
        if sh:
            record_script(sh)


def _extended_api() -> dict[str, Any]:
    return _EXTENDED_API_STATE | {
        "OP": OP,
        "ScriptBuilder": ScriptBuilder,
        "CALL_ALL": CALL_ALL,
        "NETWORK_MAINNET": NETWORK_MAINNET,
        "compare_case": compare_case,
        "first_diff": first_diff,
        "hash160": hash160,
        "p256_pubkey_compressed": p256_pubkey_compressed,
        "p256_sign_deterministic": p256_sign_deterministic,
        "write_var_int": write_var_int,
        "write_var_bytes": write_var_bytes,
        "record_script": record_script,
        "record_native": record_native,
        "record_tx_scripts": record_tx_scripts,
    }

STACK_TYPES = {
    "Any": 0x00,
    "Pointer": 0x10,
    "Boolean": 0x20,
    "Integer": 0x21,
    "ByteString": 0x28,
    "Buffer": 0x30,
    "Array": 0x40,
    "Struct": 0x41,
    "Map": 0x48,
    "InteropInterface": 0x60,
}

CALL_ALL = 0x0F
CALL_STATES = 0x03
CALL_READ_STATES = 0x01
CALL_ALLOW_CALL = 0x04
CALL_ALLOW_NOTIFY = 0x08

NETWORK_MAINNET = 860_833_102

# Minimal pure-Python NIST P-256 ECDSA signer for differential crypto/tx tests.
P256_P = 0xFFFFFFFF00000001000000000000000000000000FFFFFFFFFFFFFFFFFFFFFFFF
P256_A = P256_P - 3
P256_B = 0x5AC635D8AA3A93E7B3EBBD55769886BC651D06B0CC53B0F63BCE3C3E27D2604B
P256_GX = 0x6B17D1F2E12C4247F8BCE6E563A440F277037D812DEB33A0F4A13945D898C296
P256_GY = 0x4FE342E2FE1A7F9B8EE7EB4A7C0F9E162BCE33576B315ECECBB6406837BF51F5
P256_N = 0xFFFFFFFF00000000FFFFFFFFFFFFFFFFBCE6FAADA7179E84F3B9CAC2FC632551


def _ec_add(p1: tuple[int, int] | None, p2: tuple[int, int] | None) -> tuple[int, int] | None:
    if p1 is None:
        return p2
    if p2 is None:
        return p1
    x1, y1 = p1
    x2, y2 = p2
    if x1 == x2:
        if (y1 + y2) % P256_P == 0:
            return None
        lam = ((3 * x1 * x1 + P256_A) * pow(2 * y1, -1, P256_P)) % P256_P
    else:
        lam = ((y2 - y1) * pow((x2 - x1) % P256_P, -1, P256_P)) % P256_P
    x3 = (lam * lam - x1 - x2) % P256_P
    y3 = (lam * (x1 - x3) - y1) % P256_P
    return (x3, y3)


def _ec_mul(k: int, point: tuple[int, int] = (P256_GX, P256_GY)) -> tuple[int, int] | None:
    res = None
    cur: tuple[int, int] | None = point
    while k:
        if k & 1:
            res = _ec_add(res, cur)
        cur = _ec_add(cur, cur)
        k >>= 1
    return res


def p256_pubkey_compressed(priv: int) -> bytes:
    pt = _ec_mul(priv)
    assert pt is not None
    x, y = pt
    return bytes([0x02 | (y & 1)]) + x.to_bytes(32, "big")


def p256_pubkey_uncompressed(priv: int) -> bytes:
    pt = _ec_mul(priv)
    assert pt is not None
    x, y = pt
    return b"\x04" + x.to_bytes(32, "big") + y.to_bytes(32, "big")


def p256_sign_deterministic(priv: int, msg: bytes, nonce_seed: int = 0xCAFEBABE) -> bytes:
    z = int.from_bytes(hashlib.sha256(msg).digest(), "big")
    k = ((z ^ nonce_seed ^ priv) % (P256_N - 1)) + 1
    pt = _ec_mul(k)
    assert pt is not None
    r = pt[0] % P256_N
    s = (pow(k, -1, P256_N) * (z + r * priv)) % P256_N
    if s > P256_N // 2:
        s = P256_N - s
    return r.to_bytes(32, "big") + s.to_bytes(32, "big")


def hash160(script: bytes) -> bytes:
    return hashlib.new("ripemd160", hashlib.sha256(script).digest()).digest()


def uint160_from_hex_display(h: str) -> bytes:
    raw = bytes.fromhex(h[2:] if h.startswith("0x") else h)
    return raw[::-1]


def write_var_int(n: int) -> bytes:
    if n < 0xFD:
        return bytes([n])
    if n <= 0xFFFF:
        return b"\xFD" + struct.pack("<H", n)
    if n <= 0xFFFFFFFF:
        return b"\xFE" + struct.pack("<I", n)
    return b"\xFF" + struct.pack("<Q", n)


def write_var_bytes(b: bytes) -> bytes:
    return write_var_int(len(b)) + b


def syscall_id(name: str) -> bytes:
    return hashlib.sha256(name.encode("ascii")).digest()[:4]


class ScriptBuilder:
    def __init__(self) -> None:
        self.buf = bytearray()

    def op(self, name: str, operand: bytes = b"") -> "ScriptBuilder":
        self.buf.append(OP[name])
        self.buf.extend(operand)
        return self

    def raw(self, data: bytes) -> "ScriptBuilder":
        self.buf.extend(data)
        return self

    def push_int(self, val: int) -> "ScriptBuilder":
        if val == -1:
            return self.op("PUSHM1")
        if 0 <= val <= 16:
            self.buf.append(OP["PUSH0"] + val)
            return self
        for target_bytes, op_name in [
            (1, "PUSHINT8"),
            (2, "PUSHINT16"),
            (4, "PUSHINT32"),
            (8, "PUSHINT64"),
            (16, "PUSHINT128"),
            (32, "PUSHINT256"),
        ]:
            lo = -(1 << (target_bytes * 8 - 1))
            hi = (1 << (target_bytes * 8 - 1)) - 1
            if lo <= val <= hi:
                return self.op(op_name, val.to_bytes(target_bytes, "little", signed=True))
        raise ValueError(f"integer too wide: {val}")

    def push_bytes(self, data: bytes) -> "ScriptBuilder":
        n = len(data)
        if n <= 0xFF:
            return self.op("PUSHDATA1", bytes([n]) + data)
        if n <= 0xFFFF:
            return self.op("PUSHDATA2", struct.pack("<H", n) + data)
        return self.op("PUSHDATA4", struct.pack("<I", n) + data)

    def push_str(self, text: str) -> "ScriptBuilder":
        return self.push_bytes(text.encode("utf-8"))

    def syscall(self, name: str) -> "ScriptBuilder":
        return self.op("SYSCALL", syscall_id(name))

    def pack_array(self, items_fn) -> "ScriptBuilder":
        items = list(items_fn)
        for push_fn in reversed(items):
            push_fn(self)
        return self.push_int(len(items)).op("PACK")

    def call_contract(
        self,
        contract_le: bytes,
        method: str,
        call_flags: int,
        arg_pushers: list,
    ) -> "ScriptBuilder":
        record_native(contract_le, method)
        # Pack args in forward order? Wait: NeoVM PACK pops TOP first as array[0]!
        # So pushing args in REVERSE order makes arg_pushers[0] end up at index 0.
        for fn in reversed(arg_pushers):
            fn(self)
        self.push_int(len(arg_pushers)).op("PACK")
        self.push_int(call_flags)
        self.push_str(method)
        self.push_bytes(contract_le)
        return self.syscall("System.Contract.Call")

    def to_hex(self) -> str:
        return self.buf.hex()

    def to_bytes(self) -> bytes:
        return bytes(self.buf)


class Worker:
    def __init__(self, cmd: list[str], name: str) -> None:
        self.name = name
        # A noisy worker must not block on a full stderr pipe while the parent
        # waits for the next JSON response.
        self._stderr = tempfile.TemporaryFile()
        try:
            self.proc = subprocess.Popen(
                cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self._stderr,
                text=True, encoding="utf-8", bufsize=1, cwd=str(ROOT),
            )
        except BaseException:
            self._stderr.close()
            raise

    def call(self, payload: dict[str, Any]) -> dict[str, Any]:
        assert self.proc.stdin is not None and self.proc.stdout is not None
        try:
            self.proc.stdin.write(json.dumps(payload, separators=(",", ":")) + "\n")
            self.proc.stdin.flush()
            for line in self.proc.stdout:
                if line.startswith("@PARITY@"):
                    return json.loads(line[8:])
            raise EOFError("no response")
        except (EOFError, OSError, json.JSONDecodeError) as exc:
            size = self._stderr.seek(0, os.SEEK_END)
            self._stderr.seek(max(0, size - 8192))
            detail = self._stderr.read().decode("utf-8", errors="replace")
            raise RuntimeError(f"{self.name} failed during {payload.get('op')}: {exc}\n{detail}") from exc

    def close(self) -> None:
        try:
            if self.proc.stdin:
                self.proc.stdin.close()
            self.proc.wait(timeout=5)
        except (OSError, subprocess.TimeoutExpired):
            self.proc.kill()
            self.proc.wait()
        finally:
            if self.proc.stdout:
                self.proc.stdout.close()
            self._stderr.close()


def first_diff(a: Any, b: Any, path: str = "$") -> str | None:
    if type(a) is not type(b):
        return f"{path}: type {type(a).__name__} != {type(b).__name__} ({a!r} vs {b!r})"
    if isinstance(a, dict):
        ka = set(a.keys())
        kb = set(b.keys())
        if ka != kb:
            return f"{path}: keys differ only_cs={sorted(ka - kb)} only_rs={sorted(kb - ka)}"
        for k in sorted(ka):
            d = first_diff(a[k], b[k], f"{path}.{k}")
            if d is not None:
                return d
        return None
    if isinstance(a, list):
        if len(a) != len(b):
            return f"{path}: len {len(a)} != {len(b)}"
        for idx, (xa, xb) in enumerate(zip(a, b)):
            d = first_diff(xa, xb, f"{path}[{idx}]")
            if d is not None:
                return d
        return None
    if a != b:
        sa = repr(a)
        sb = repr(b)
        if len(sa) > 140:
            sa = sa[:140] + "..."
        if len(sb) > 140:
            sb = sb[:140] + "..."
        return f"{path}: {sa} != {sb}"
    return None


def compare_case(
    suite: str,
    name: str,
    req: dict[str, Any],
    cs_worker: Worker,
    rs_worker: Worker,
    failures: list[dict[str, Any]],
    expected_tx_states: list[str] | None = None,
) -> bool:
    if isinstance(req.get("script_hex"), str):
        record_script(req["script_hex"])
    if isinstance(req.get("tx_hex"), str):
        record_tx_scripts([req["tx_hex"]])
    if isinstance(req.get("txs"), list):
        record_tx_scripts(req["txs"])
    if isinstance(req.get("blocks"), list):
        for b in req["blocks"]:
            if isinstance(b, dict) and isinstance(b.get("txs"), list):
                record_tx_scripts(b["txs"])
    cs = cs_worker.call(req)
    rs = rs_worker.call(req)

    if (isinstance(cs, dict) and "harness_error" in cs) or (
        isinstance(rs, dict) and "harness_error" in rs
    ):
        diff = f"harness_error: cs={cs.get('harness_error') if isinstance(cs, dict) else None!r} rs={rs.get('harness_error') if isinstance(rs, dict) else None!r}"
        failures.append({"suite": suite, "name": name, "diff": diff, "req": req, "cs": cs, "rs": rs})
        return False

    # Compare normalized view (skip raw fault string text mismatch since error phrasing differs).
    def norm(res: dict[str, Any]) -> dict[str, Any]:
        out = dict(res)
        if "fault" in out:
            out["fault_present"] = out["fault"] is not None
            del out["fault"]
        def _norm_tx_list(tx_list: list[Any]) -> list[Any]:
            norm_txs = []
            for tx_r in tx_list:
                if isinstance(tx_r, dict):
                    tx_copy = dict(tx_r)
                    if "fault" in tx_copy:
                        tx_copy["fault_present"] = tx_copy["fault"] is not None
                        del tx_copy["fault"]
                    norm_txs.append(tx_copy)
                else:
                    norm_txs.append(tx_r)
            return norm_txs

        if "tx_results" in out and isinstance(out["tx_results"], list):
            out["tx_results"] = _norm_tx_list(out["tx_results"])
        if "per_block" in out and isinstance(out["per_block"], list):
            norm_blocks = []
            for blk in out["per_block"]:
                if isinstance(blk, dict) and isinstance(blk.get("tx_results"), list):
                    blk_copy = dict(blk)
                    blk_copy["tx_results"] = _norm_tx_list(blk["tx_results"])
                    norm_blocks.append(blk_copy)
                else:
                    norm_blocks.append(blk)
            out["per_block"] = norm_blocks
        if out.get("op") in ("parse_manifest", "verify_signer") or "error" in out:
            if "error" in out:
                out["error_present"] = bool(out["error"])
                del out["error"]
        return out

    diff = first_diff(norm(cs), norm(rs))
    if diff is None and expected_tx_states is not None:
        if req.get("op") == "exec_blocks" or (expected_tx_states and isinstance(expected_tx_states[0], list)):
            actual = [
                [t.get("vm_state") for t in b.get("tx_results", [])]
                for b in rs.get("per_block", [])
                if isinstance(b, dict) and "tx_results" in b
            ]
            if actual != expected_tx_states:
                diff = f"$.per_block[*].tx_results[*].vm_state: expected {expected_tx_states}, got {actual}"
        else:
            actual = [t.get("vm_state") for t in rs.get("tx_results", [])]
            if actual != expected_tx_states:
                diff = f"$.tx_results[*].vm_state: expected {expected_tx_states}, got {actual}"
    if diff is not None:
        failures.append({
            "suite": suite,
            "name": name,
            "request": req,
            "diff": diff,
            "csharp": cs,
            "rust": rs,
        })
        return False
    return True


def build_single_sig_tx_bytes(priv: int, valid_until: int, nonce: int = 1, valid_sig: bool = True, uncompressed: bool = False) -> tuple[bytes, bytes]:
    pub = p256_pubkey_uncompressed(priv) if uncompressed else p256_pubkey_compressed(priv)
    ver = (
        ScriptBuilder()
        .push_bytes(pub)
        .syscall("System.Crypto.CheckSig")
        .to_bytes()
    )
    acct = hash160(ver)
    # Build unsigned tx body for sign data
    script = ScriptBuilder().op("RET").to_bytes()
    unsigned = bytearray()
    unsigned.append(0)  # Version
    unsigned.extend(struct.pack("<I", nonce))
    unsigned.extend(struct.pack("<q", 0))  # SystemFee
    unsigned.extend(struct.pack("<q", 10_000_000))  # NetworkFee
    unsigned.extend(struct.pack("<I", valid_until))
    # Signers: 1 signer
    unsigned.extend(write_var_int(1))
    unsigned.extend(acct)
    unsigned.append(0x01)  # CalledByEntry
    # Attributes: 0
    unsigned.extend(write_var_int(0))
    # Script
    unsigned.extend(write_var_bytes(script))

    tx_hash = hashlib.sha256(hashlib.sha256(bytes(unsigned)).digest()).digest()
    sign_data = struct.pack("<I", NETWORK_MAINNET) + tx_hash
    sig = p256_sign_deterministic(priv, sign_data) if valid_sig else bytes([0x11] * 64)
    inv = ScriptBuilder().push_bytes(sig).to_bytes()

    full = bytearray(unsigned)
    full.extend(write_var_int(1))  # 1 witness
    full.extend(write_var_bytes(inv))
    full.extend(write_var_bytes(ver))
    return bytes(full), acct


def build_multisig_tx_bytes(
    m: int,
    n: int,
    priv_keys: list[int],
    valid_until: int,
    use_pushint8_for_m: bool = False,
    use_pushint8_for_n: bool = False,
    valid_sigs: bool = True,
) -> tuple[bytes, bytes]:
    assert len(priv_keys) == n
    # C# CheckMultisig / CreateMultiSigRedeemScript sorts by encoded point bytes (big-endian compressed)
    pubs = sorted([p256_pubkey_compressed(k) for k in priv_keys])
    pub_to_priv = {p256_pubkey_compressed(k): k for k in priv_keys}

    ver_sb = ScriptBuilder()
    if use_pushint8_for_m:
        ver_sb.op("PUSHINT8", bytes([m & 0xFF]))
    else:
        ver_sb.push_int(m)
    for pk in pubs:
        ver_sb.push_bytes(pk)
    if use_pushint8_for_n:
        ver_sb.op("PUSHINT8", bytes([n & 0xFF]))
    else:
        ver_sb.push_int(n)
    ver_sb.syscall("System.Crypto.CheckMultisig")
    ver = ver_sb.to_bytes()
    acct = hash160(ver)

    script = ScriptBuilder().op("RET").to_bytes()
    unsigned = bytearray()
    unsigned.append(0)
    unsigned.extend(struct.pack("<I", 42))
    unsigned.extend(struct.pack("<q", 0))
    unsigned.extend(struct.pack("<q", 200_000_000))  # 2 GAS network fee covers 128-key cost
    unsigned.extend(struct.pack("<I", valid_until))
    unsigned.extend(write_var_int(1))
    unsigned.extend(acct)
    unsigned.append(0x01)
    unsigned.extend(write_var_int(0))
    unsigned.extend(write_var_bytes(script))

    tx_hash = hashlib.sha256(hashlib.sha256(bytes(unsigned)).digest()).digest()
    sign_data = struct.pack("<I", NETWORK_MAINNET) + tx_hash

    inv_sb = ScriptBuilder()
    for i in range(m):
        priv = pub_to_priv[pubs[i]]
        sig = p256_sign_deterministic(priv, sign_data, 0x100 + i) if valid_sigs else bytes([0x22] * 64)
        inv_sb.push_bytes(sig)
    inv = inv_sb.to_bytes()

    full = bytearray(unsigned)
    full.extend(write_var_int(1))
    full.extend(write_var_bytes(inv))
    full.extend(write_var_bytes(ver))
    return bytes(full), acct


def build_nef3(script: bytes, compiler: bytes = b"parity-oracle") -> bytes:
    buf = bytearray()
    buf.extend(b"NEF3")
    buf.extend(compiler[:64].ljust(64, b"\x00"))
    buf.extend(write_var_bytes(b""))  # source
    buf.append(0)  # reserved
    buf.extend(write_var_int(0))  # tokens count
    buf.extend(b"\x00\x00")  # reserved
    buf.extend(write_var_bytes(script))
    checksum = hashlib.sha256(hashlib.sha256(bytes(buf)).digest()).digest()[:4]
    buf.extend(checksum)
    return bytes(buf)


def build_app_tx_bytes(
    sender_acct: bytes,
    script: bytes,
    sys_fee: int = 100_000_000,
    net_fee: int = 100_000,
    valid_until: int = 100,
    nonce: int = 1,
    scopes: int = 0x01,
    conflicts_hashes: list[bytes] | None = None,
) -> bytes:
    attrs = conflicts_hashes or []
    unsigned = bytearray()
    unsigned.append(0)
    unsigned.extend(struct.pack("<I", nonce))
    unsigned.extend(struct.pack("<q", sys_fee))
    unsigned.extend(struct.pack("<q", net_fee))
    unsigned.extend(struct.pack("<I", valid_until))
    unsigned.extend(write_var_int(1))
    unsigned.extend(sender_acct)
    unsigned.append(scopes)
    unsigned.extend(write_var_int(len(attrs)))
    for h in attrs:
        unsigned.append(0x21)  # TransactionAttributeType.Conflicts
        unsigned.extend(h)
    unsigned.extend(write_var_bytes(script))

    full = bytearray(unsigned)
    full.extend(write_var_int(1))
    full.extend(write_var_bytes(b""))
    full.extend(write_var_bytes(bytes([OP["PUSHT"]])))
    return bytes(full)


def suite_native_surface(cs: Worker, rs: Worker, failures: list[dict[str, Any]]) -> tuple[int, dict[str, bytes]]:
    total = 0
    native_hashes: dict[str, bytes] = {}
    for hf in ALL_HARDFORKS:
        req = {"op": "native_surface", "hardfork": hf}
        total += 1
        cs_res = cs.call(req)
        rs_res = rs.call(req)
        diff = first_diff(cs_res, rs_res)
        if diff is not None:
            failures.append({
                "suite": "native-surface",
                "name": f"native_surface_{hf}",
                "request": req,
                "diff": diff,
                "csharp": cs_res,
                "rust": rs_res,
            })
        if hf == "huyao" and "contracts" in cs_res:
            for c in cs_res["contracts"]:
                native_hashes[c["name"]] = uint160_from_hex_display(c["hash"])
    return total, native_hashes


def _sum_loop(iterations: int, initial: int = 0) -> bytes:
    """Sum 0..iterations-1 in two local slots with a forward guard and a back edge."""
    sb = ScriptBuilder().op("INITSLOT", bytes([2, 0]))
    sb.push_int(0).op("STLOC0").push_int(initial).op("STLOC1")
    start = len(sb.buf)
    sb.op("LDLOC0").push_int(iterations)
    guard = len(sb.buf)
    sb.op("JMPGE_L", bytes(4))
    sb.op("LDLOC1").op("LDLOC0").op("ADD").op("STLOC1")
    sb.op("LDLOC0").op("INC").op("STLOC0")
    sb.op("JMP_L", struct.pack("<i", start - len(sb.buf)))
    struct.pack_into("<i", sb.buf, guard + 1, len(sb.buf) - guard)
    return sb.op("LDLOC1").op("RET").to_bytes()


def suite_jit_verify(
    cs: Worker, rs: Worker, hashes: dict[str, bytes], failures: list[dict[str, Any]]
) -> int:
    """Check optimized and diagnostic execution against the same C# gas boundaries."""
    cases: list[tuple[str, bytes, int | None]] = [
        (f"sum_{n}", _sum_loop(n), n * (n - 1) // 2) for n in (0, 1, 3, 4, 5, 41, 257)
    ]
    # The accumulator overflows i64 part way through the loop. The interpreter
    # must resume with all previously completed iterations accounted for.
    initial = (1 << 63) - 17
    cases.append(("wide_sum", _sum_loop(41, initial), initial + 820))
    packed = ScriptBuilder().call_contract(
        hashes["StdLib"], "serialize", CALL_ALL, [lambda sb: sb.push_bytes(b"neo-rs")]
    ).op("DROP").to_bytes()
    cases.append(("packed_call", packed * 12 + bytes([OP["RET"]]), None))

    def comparable(reply: dict[str, Any]) -> dict[str, Any]:
        return {**reply, "fault": reply.get("fault") is not None}

    total = 0
    for fork in ("gorgon", "huyao", "iara"):
        for name, script, expected in cases:
            base = {"op": "exec_script", "hardfork": fork, "script_hex": script.hex()}
            record_script(base["script_hex"])
            reference = cs.call({**base, "gas_limit": 1_000_000_000})
            fee = reference.get("fee_consumed")
            stack = [] if expected is None else [{"t": "Integer", "v": str(expected)}]
            if (reference.get("vm_state") != "HALT" or reference.get("result_stack") != stack
                    or not isinstance(fee, int) or fee <= 0):
                raise RuntimeError(f"invalid loop reference for {fork}/{name}: {reference}")
            for limit in (fee // 2, fee - 1, fee, fee + 1, 1_000_000_000):
                req = {**base, "gas_limit": limit}
                want = reference if limit == 1_000_000_000 else cs.call(req)
                if want.get("vm_state") != ("HALT" if limit >= fee else "FAULT"):
                    raise RuntimeError(f"unexpected gas boundary for {fork}/{name}/{limit}: {want}")
                for mode in ("auto", "interpreter"):
                    total += 1
                    actual_req = {**req, "exec_mode": mode}
                    reply = rs.call(actual_req)
                    diff = first_diff(comparable(want), comparable(reply))
                    if diff is not None:
                        failures.append({
                            "suite": "jit-verify", "name": f"{fork}/{name}/{limit}/{mode}",
                            "request": actual_req, "diff": diff, "csharp": want, "rust": reply,
                        })
    return total


def suite_opcodes(cs: Worker, rs: Worker, failures: list[dict[str, Any]]) -> int:
    cases: list[tuple[str, str, ScriptBuilder]] = []

    def add(name: str, hf: str, sb: ScriptBuilder) -> None:
        cases.append((name, hf, sb))

    # 1. Arithmetic & Shifts across Faun vs Gorgon
    for hf in ("faun", "gorgon", "huyao"):
        for a, b in [(7, 3), (-7, 3), (7, -3), (-7, -3), (0, 5), ((1 << 255) - 1, 1), (-(1 << 255), -1)]:
            add(f"add_{hf}_{a}_{b}", hf, ScriptBuilder().push_int(a).push_int(b).op("ADD").op("RET"))
            add(f"sub_{hf}_{a}_{b}", hf, ScriptBuilder().push_int(a).push_int(b).op("SUB").op("RET"))
            add(f"mul_{hf}_{a}_{b}", hf, ScriptBuilder().push_int(a).push_int(b).op("MUL").op("RET"))
            if b != 0:
                add(f"div_{hf}_{a}_{b}", hf, ScriptBuilder().push_int(a).push_int(b).op("DIV").op("RET"))
                add(f"mod_{hf}_{a}_{b}", hf, ScriptBuilder().push_int(a).push_int(b).op("MOD").op("RET"))

        for sh in (0, 1, 8, 63, 64, 256, 257, -1):
            add(f"shl_int_{hf}_{sh}", hf, ScriptBuilder().push_int(3).push_int(sh).op("SHL").op("RET"))
            add(f"shr_int_{hf}_{sh}", hf, ScriptBuilder().push_int(-1024).push_int(sh).op("SHR").op("RET"))
        # Gorgon zero-shift ByteString -> Integer vs ByteString
        add(f"shl_bs_0_{hf}", hf, ScriptBuilder().push_bytes(b"\x05").push_int(0).op("SHL").op("RET"))
        add(f"shr_bool_0_{hf}", hf, ScriptBuilder().op("PUSHT").push_int(0).op("SHR").op("RET"))
        # POW boundaries & pop order
        add(f"pow_2_10_{hf}", hf, ScriptBuilder().push_int(2).push_int(10).op("POW").op("RET"))
        add(f"pow_1_256_{hf}", hf, ScriptBuilder().push_int(1).push_int(256).op("POW").op("RET"))
        add(f"pow_0_0_{hf}", hf, ScriptBuilder().push_int(0).push_int(0).op("POW").op("RET"))
        add(f"pow_2_256_{hf}", hf, ScriptBuilder().push_int(2).push_int(256).op("POW").op("RET"))
        add(f"pow_pop_order_{hf}", hf, ScriptBuilder().op("NEWARRAY0").push_int(-1).op("POW").op("RET"))
        add(f"sqrt_neg_{hf}", hf, ScriptBuilder().push_int(-1).op("SQRT").op("RET"))
        add(f"modpow_inv_{hf}", hf, ScriptBuilder().push_int(3).push_int(-1).push_int(11).op("MODPOW").op("RET"))
        add(f"modpow_neg_{hf}", hf, ScriptBuilder().push_int(-3).push_int(3).push_int(-5).op("MODPOW").op("RET"))
        add(f"modmul_div0_{hf}", hf, ScriptBuilder().push_int(2).push_int(3).push_int(0).op("MODMUL").op("RET"))

    # 2. Compound ops + PICKITEM / SETITEM / TRY-CATCH exception strings + Huyao SETITEM signed buffer byte
    for hf in ("gorgon", "huyao"):
        add(f"setitem_buf_neg1_{hf}", hf, ScriptBuilder().push_int(2).op("NEWBUFFER").op("DUP").push_int(0).push_int(-1).op("SETITEM").op("RET"))
        add(f"setitem_buf_256_{hf}", hf, ScriptBuilder().push_int(2).op("NEWBUFFER").op("DUP").push_int(0).push_int(256).op("SETITEM").op("RET"))
        # Catchable PICKITEM / SETITEM exception strings on Array, Buffer, ByteString, Map
        # TRY(catch=9, finally=0): [NEWARRAY0, PUSH0, PICKITEM, ENDTRY(3), catch: RET, end: RET]
        add(
            f"pickitem_arr_oob_catch_{hf}",
            hf,
            ScriptBuilder().op("TRY", bytes([8, 0])).op("NEWARRAY0").op("PUSH0").op("PICKITEM").op("ENDTRY", bytes([3])).op("RET").op("RET"),
        )
        add(
            f"pickitem_map_miss_catch_{hf}",
            hf,
            ScriptBuilder().op("TRY", bytes([11, 0])).op("NEWMAP").push_str("abc").op("PICKITEM").op("ENDTRY", bytes([3])).op("RET").op("RET"),
        )
        add(
            f"pickitem_buf_neg_catch_{hf}",
            hf,
            ScriptBuilder().op("TRY", bytes([9, 0])).op("PUSH2").op("NEWBUFFER").op("PUSHM1").op("PICKITEM").op("ENDTRY", bytes([3])).op("RET").op("RET"),
        )
        add(
            f"pickitem_bs_oob_catch_{hf}",
            hf,
            ScriptBuilder().op("TRY", bytes([10, 0])).push_str("hi").op("PUSH5").op("PICKITEM").op("ENDTRY", bytes([3])).op("RET").op("RET"),
        )

    # 3. CONVERT & ISTYPE exhaustive grid
    builders = {
        "Null": lambda sb: sb.op("PUSHNULL"),
        "True": lambda sb: sb.op("PUSHT"),
        "False": lambda sb: sb.op("PUSHF"),
        "Int42": lambda sb: sb.push_int(42),
        "Int0": lambda sb: sb.push_int(0),
        "ByteStr": lambda sb: sb.push_bytes(b"\x2a"),
        "ByteStrEmpty": lambda sb: sb.push_bytes(b""),
        "Buffer": lambda sb: sb.push_int(2).op("NEWBUFFER"),
        "Array": lambda sb: sb.push_int(1).push_int(1).op("PACK"),
        "Struct": lambda sb: sb.push_int(1).push_int(1).op("PACKSTRUCT"),
        "Map": lambda sb: sb.op("NEWMAP"),
        "Pointer": lambda sb: sb.op("PUSHA", struct.pack("<i", 6)),
    }
    for src_name, fn in builders.items():
        for dst_name, dst_tag in STACK_TYPES.items():
            sb_conv = ScriptBuilder()
            fn(sb_conv)
            sb_conv.op("CONVERT", bytes([dst_tag])).op("RET")
            add(f"convert_{src_name}_to_{dst_name}", "huyao", sb_conv)

            sb_is = ScriptBuilder()
            fn(sb_is)
            sb_is.op("ISTYPE", bytes([dst_tag])).op("RET")
            add(f"istype_{src_name}_is_{dst_name}", "huyao", sb_is)

    # 4. Buffer aliasing, Struct clone semantics, Map keys, Deep RC cleanup
    add(
        "struct_value_semantics",
        "huyao",
        ScriptBuilder()
        .push_int(1).op("PUSH1").op("PACKSTRUCT")
        .op("DUP")
        .push_int(0).push_int(99).op("SETITEM")
        .op("RET"),
    )
    add(
        "array_alias_mutation",
        "huyao",
        ScriptBuilder()
        .push_int(1).op("PUSH1").op("PACK")
        .op("DUP")
        .push_int(0).push_int(99).op("SETITEM")
        .op("RET"),
    )
    add(
        "splice_memcpy_cat",
        "huyao",
        ScriptBuilder()
        .push_int(5).op("NEWBUFFER")
        .op("DUP").push_int(1).push_str("abc").push_int(1).push_int(2).op("MEMCPY")
        .push_str("!").op("CAT")
        .op("RET"),
    )
    add(
        "try_finally_exception_rethrow",
        "huyao",
        ScriptBuilder()
        .op("TRY", bytes([10, 0]))
        .op("TRY", bytes([0, 4]))
        .push_str("boom").op("THROW")
        .op("ENDFINALLY")
        .op("ENDTRY", bytes([3]))
        .op("RET")
        .op("RET"),
    )

    # 5. Subroutines (CALL / CALL_L / CALLA / PUSHA / INITSSLOT / INITSLOT / LDSFLD / STSFLD / LDARG / STARG)
    # PUSHA target = RET after CALLA: [INITSSLOT 1, PUSH7, STSFLD0, CALL(5), PUSH2, PUSH3, CALL_L(8), ADD, RET, LDSFLD0, RET, INITSLOT(1,1), LDARG0, STLOC0, LDLOC0, INC, STLOC0, LDLOC0, RET]
    # Simpler clean helper subroutine offsets computed explicitly:
    # CALL(12) calls helper at offset 12:
    #   0: INITSSLOT 1 (2B) -> [2] PUSH10 (1B) -> [3] STSFLD0 (1B) -> [4] CALL(off=8) (2B, target=4+8=12) -> [6] RET (1B) -> [7] NOP*5 -> [12] INITSLOT(0,1) (3B) -> [15] LDSFLD0 (1B) -> [16] INC (1B) -> [17] RET (1B)
    sb_call = (
        ScriptBuilder()
        .op("INITSSLOT", bytes([1]))
        .push_int(10)
        .op("STSFLD0")
        .op("CALL", struct.pack("<b", 8))
        .op("RET")
        .op("NOP").op("NOP").op("NOP").op("NOP").op("NOP")
        .op("INITSLOT", bytes([0, 1]))
        .op("LDSFLD0")
        .op("INC")
        .op("RET")
    )
    add("subroutine_call_static_slot", "huyao", sb_call)

    # CALL_L + CALLA + PUSHA cross-offset equality
    # 0: PUSHA(+14 -> 14) (5B) -> [5] DUP (1B) -> [6] EQUAL (1B) -> [7] ASSERT (1B) -> [8] CALL_L(+6 -> 14) (5B) -> [13] RET (1B) -> [14] push_int(8) (1B) -> [15] RET (1B)
    sb_call_l = (
        ScriptBuilder()
        .op("PUSHA", struct.pack("<i", 14))
        .op("DUP").op("EQUAL").op("ASSERT")
        .op("CALL_L", struct.pack("<i", 6))
        .op("RET")
        .push_int(8).op("RET")
    )
    add("call_l_and_pusha_eq", "huyao", sb_call_l)

    # CALLA + INITSLOT args & STARG0:
    # 0: PUSH4 (1B) -> [1] PUSHA(+9 -> 10) (5B) -> [6] CALLA (1B) -> [7] RET (1B) -> [8] NOP*2 -> [10] INITSLOT(0,1) (3B) -> [13] LDARG0 (1B) -> [14] INC (1B) -> [15] STARG0 (1B) -> [16] LDARG0 (1B) -> [17] RET (1B)
    sb_calla = (
        ScriptBuilder()
        .push_int(4)
        .op("PUSHA", struct.pack("<i", 9))
        .op("CALLA")
        .op("RET")
        .op("NOP").op("NOP")
        .op("INITSLOT", bytes([0, 1]))
        .op("LDARG0").op("INC").op("STARG0").op("LDARG0").op("RET")
    )
    add("calla_init_starg0", "huyao", sb_calla)

    # 6. Extended control flow & assertion messages (ABORT / ABORTMSG / ASSERT / ASSERTMSG null vs text)
    add("abort_basic", "huyao", ScriptBuilder().op("ABORT"))
    add("abortmsg_text", "huyao", ScriptBuilder().push_str("stop-here").op("ABORTMSG"))
    add("assertmsg_false_null", "huyao", ScriptBuilder().op("PUSHF").op("PUSHNULL").op("ASSERTMSG").op("RET"))
    add("assertmsg_false_text", "huyao", ScriptBuilder().op("PUSHF").push_str("bad-assert").op("ASSERTMSG").op("RET"))
    add("assertmsg_true", "huyao", ScriptBuilder().op("PUSHT").push_str("ignored").op("ASSERTMSG").push_int(5).op("RET"))
    add("try_l_endtry_l", "huyao", ScriptBuilder().op("TRY_L", struct.pack("<ii", 12, 0)).push_int(1).op("THROW").op("ENDTRY_L", struct.pack("<i", 7)).op("DROP").push_int(42).op("RET"))

    # 7. Splice / Buffer / Map / Compound edge cases
    add("splice_cat_left_right_substr", "huyao", ScriptBuilder().push_str("abcdef").push_int(2).push_int(3).op("SUBSTR").push_str("xy").push_int(1).op("LEFT").op("CAT").push_str("pqrs").push_int(2).op("RIGHT").op("CAT").op("RET"))
    add("splice_negative_bounds_fault", "huyao", ScriptBuilder().push_str("abc").push_int(-1).op("LEFT").op("RET"))
    add("within_bounds", "huyao", ScriptBuilder().push_int(5).push_int(5).push_int(10).op("WITHIN").push_int(10).push_int(5).push_int(10).op("WITHIN").op("PUSH2").op("PACK").op("RET"))
    add("modpow_mod1", "huyao", ScriptBuilder().push_int(5).push_int(3).push_int(1).op("MODPOW").op("RET"))
    add("modmul_large", "huyao", ScriptBuilder().push_int((1 << 128) - 1).push_int((1 << 64) + 3).push_int(1_000_000_007).op("MODMUL").op("RET"))
    add("sqrt_exact_and_floor", "huyao", ScriptBuilder().push_int(0).op("SQRT").push_int(15).op("SQRT").push_int(16).op("SQRT").op("PUSH3").op("PACK").op("RET"))

    # Map & Array compound mutations: PACKMAP / HASKEY / KEYS / VALUES / REMOVE / CLEARITEMS / POPITEM / REVERSEITEMS
    sb_map_clean = (
        ScriptBuilder()
        .op("NEWMAP")
        .op("DUP").push_str("k1").push_int(11).op("SETITEM")
        .op("DUP").push_str("k2").push_int(22).op("SETITEM")
        .op("DUP").push_str("k1").op("HASKEY").op("SWAP")
        .op("DUP").push_str("k1").op("REMOVE")
        .op("DUP").op("KEYS").op("SIZE").op("SWAP")
        .op("DUP").op("VALUES").op("SIZE").op("SWAP")
        .op("DUP").op("CLEARITEMS")
        .op("SIZE")
        .op("PUSH4").op("PACK")
        .op("RET")
    )
    add("map_full_lifecycle", "huyao", sb_map_clean)
    sb_arr_ops = (
        ScriptBuilder()
        .push_int(3).push_int(2).push_int(1).push_int(3).op("PACK")
        .op("DUP").op("REVERSEITEMS")
        .op("DUP").op("POPITEM")
        .op("SWAP").op("POPITEM")
        .op("SWAP").op("CLEARITEMS")
        .op("PUSH3").op("PACK")
        .op("RET")
    )
    add("array_reverse_pop_clear", "huyao", sb_arr_ops)

    # Struct value-copy on APPEND & SETITEM
    sb_struct_append = (
        ScriptBuilder()
        .op("NEWARRAY0")
        .push_int(7).op("PUSH1").op("PACKSTRUCT")
        .op("OVER").op("OVER").op("APPEND")
        .op("DUP").push_int(0).push_int(88).op("SETITEM")
        .op("PUSH2").op("PACK")
        .op("RET")
    )
    add("struct_append_clones_element", "huyao", sb_struct_append)

    cases.extend(parity_extended.build_full_opcode_cases(_extended_api()))

    passed = 0
    for name, hf, sb in cases:
        req = {"op": "exec_script", "hardfork": hf, "script_hex": sb.to_hex()}
        if compare_case("opcodes", name, req, cs, rs, failures):
            passed += 1
    return len(cases)


def suite_syscalls(
    cs: Worker,
    rs: Worker,
    hashes: dict[str, bytes],
    failures: list[dict[str, Any]],
) -> int:
    cases: list[tuple[str, dict[str, Any]]] = []
    # Self script hash for deploying a mock contract if needed, or native calls + Storage syscalls!
    std_le = hashes["StdLib"]

    for hf in ("echidna", "faun", "gorgon", "huyao"):
        # Storage Put / Get / Delete / Find + Iterator exhausted Value()
        sb_iter = (
            ScriptBuilder()
            .push_str("v2").push_str("pfx_b").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
            .push_str("v1").push_str("pfx_a").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
            .push_int(0x04)  # ValuesOnly
            .push_str("pfx_")
            .syscall("System.Storage.GetContext")
            .syscall("System.Storage.Find")
            # Consume until Next -> false, then call Value()!
            .op("DUP").syscall("System.Iterator.Next").op("DROP")
            .op("DUP").syscall("System.Iterator.Next").op("DROP")
            .op("DUP").syscall("System.Iterator.Next")  # False
            .op("SWAP").syscall("System.Iterator.Value")  # Retains "v2" in C# v3.11.3!
            .op("RET")
        )
        cases.append((
            f"storage_iter_exhausted_value_{hf}",
            {"op": "exec_script", "hardfork": hf, "script_hex": sb_iter.to_hex()},
        ))

        # Iterator.Value before Next() (must FAULT)
        sb_iter_unpos = (
            ScriptBuilder()
            .push_str("v1").push_str("k1").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
            .push_int(0).push_str("k").syscall("System.Storage.GetContext").syscall("System.Storage.Find")
            .syscall("System.Iterator.Value")
            .op("RET")
        )
        cases.append((
            f"storage_iter_before_next_{hf}",
            {"op": "exec_script", "hardfork": hf, "script_hex": sb_iter_unpos.to_hex()},
        ))

        # BurnGas + GasLeft + Runtime metadata
        sb_burn_max = (
            ScriptBuilder()
            .push_int((1 << 63) - 1)
            .syscall("System.Runtime.BurnGas")
            .op("RET")
        )
        cases.append((
            f"runtime_burn_gas_max_{hf}",
            {"op": "exec_script", "hardfork": hf, "script_hex": sb_burn_max.to_hex()},
        ))

        sb_runtime = (
            ScriptBuilder()
            .syscall("System.Runtime.Platform")
            .syscall("System.Runtime.GetNetwork")
            .syscall("System.Runtime.GetAddressVersion")
            .syscall("System.Runtime.GetTrigger")
            .syscall("System.Runtime.GetTime")
            .syscall("System.Runtime.GasLeft")
            .syscall("System.Runtime.GetRandom")
            .op("PUSH7").op("PACK")
            .op("RET")
        )
        cases.append((
            f"runtime_info_{hf}",
            {"op": "exec_script", "hardfork": hf, "script_hex": sb_runtime.to_hex()},
        ))

        # StdLib call via System.Contract.Call with Runtime.Notify
        sb_notify = (
            ScriptBuilder()
            .push_int(123).push_int(1).op("PACK")
            .push_str("TestEvt")
            .syscall("System.Runtime.Notify")
            .push_bytes(b"key").op("PUSH1").op("PACK")
            .push_int(CALL_READ_STATES)
            .push_str("base58Encode")
            .push_bytes(std_le)
            .syscall("System.Contract.Call")
            .op("RET")
        )
        cases.append((
            f"runtime_notify_and_contract_call_{hf}",
            {"op": "exec_script", "hardfork": hf, "script_hex": sb_notify.to_hex()},
        ))

    # Crypto syscalls: containerless CheckMultisig vs valid CheckSig / CheckMultisig
    priv1 = 0x123456789ABCDEF123456789ABCDEF123456789ABCDEF123456789ABCDEF1234
    pub1 = p256_pubkey_compressed(priv1)
    # 0 pubkeys containerless CheckMultisig (container check order parity)
    sb_zero_pk_containerless = (
        ScriptBuilder()
        .op("NEWARRAY0")
        .op("NEWARRAY0")
        .syscall("System.Crypto.CheckMultisig")
        .op("RET")
    )
    cases.append((
        "crypto_checkmultisig_zero_pk_containerless",
        {"op": "exec_script", "hardfork": "huyao", "script_hex": sb_zero_pk_containerless.to_hex(), "with_container": False},
    ))
    sb_invalid_sig = (
        ScriptBuilder()
        .push_bytes(b"\x01" * 64)
        .push_bytes(pub1)
        .syscall("System.Crypto.CheckSig")
        .op("RET")
    )
    cases.append((
        "crypto_checksig_invalid",
        {"op": "exec_script", "hardfork": "huyao", "script_hex": sb_invalid_sig.to_hex()},
    ))

    # CreateStandardAccount & CreateMultisigAccount
    pubs2 = sorted([p256_pubkey_compressed(11), p256_pubkey_compressed(22)])
    sb_acct = (
        ScriptBuilder()
        .push_bytes(pub1)
        .syscall("System.Contract.CreateStandardAccount")
        .push_bytes(pubs2[1]).push_bytes(pubs2[0]).push_int(2).op("PACK")
        .push_int(1)
        .syscall("System.Contract.CreateMultisigAccount")
        .op("PUSH2").op("PACK")
        .op("RET")
    )
    cases.append((
        "contract_create_accounts_huyao",
        {"op": "exec_script", "hardfork": "huyao", "script_hex": sb_acct.to_hex()},
    ))
    cases.append((
        "contract_create_accounts_gorgon",
        {"op": "exec_script", "hardfork": "gorgon", "script_hex": sb_acct.to_hex()},
    ))

    # Extended runtime, call flags, LoadScript, Local storage, FindWithStart, CheckWitness scopes
    sb_flags_entry = (
        ScriptBuilder()
        .syscall("System.Contract.GetCallFlags")
        .syscall("System.Runtime.GetExecutingScriptHash")
        .syscall("System.Runtime.GetEntryScriptHash")
        .syscall("System.Runtime.GetCallingScriptHash")
        .syscall("System.Runtime.GetInvocationCounter")
        .syscall("System.Runtime.GetScriptContainer")
        .syscall("System.Runtime.CurrentSigners")
        .push_str("hi-log").syscall("System.Runtime.Log")
        .push_int(7).op("PACK")
        .op("RET")
    )
    cases.append((
        "runtime_metadata_extended_huyao",
        {
            "op": "exec_script",
            "hardfork": "huyao",
            "script_hex": sb_flags_entry.to_hex(),
            "signers": [{"account": (b"\x11" * 20).hex(), "scopes": 0x01}],
        },
    ))

    # System.Runtime.LoadScript + restricted CallFlags
    inner_hash_script = ScriptBuilder().syscall("System.Runtime.GetExecutingScriptHash").syscall("System.Runtime.GetCallingScriptHash").op("PUSH2").op("PACK").op("RET").to_bytes()
    sb_load = (
        ScriptBuilder()
        .push_int(0)  # empty args
        .op("NEWARRAY0")
        .op("DROP")
        .push_int(CALL_READ_STATES)
        .push_bytes(inner_hash_script)
        .syscall("System.Runtime.LoadScript")
        .op("RET")
    )
    # Clean LoadScript call: LoadScript(script, callFlags, args)
    sb_load_clean = (
        ScriptBuilder()
        .op("NEWARRAY0")
        .push_int(CALL_READ_STATES)
        .push_bytes(inner_hash_script)
        .syscall("System.Runtime.LoadScript")
        .op("RET")
    )
    cases.append(("runtime_loadscript_huyao", {"op": "exec_script", "hardfork": "huyao", "script_hex": sb_load_clean.to_hex()}))

    # Direct CallNative rejection
    sb_call_native = ScriptBuilder().push_int(0).syscall("System.Contract.CallNative").op("RET")
    cases.append(("contract_callnative_reject", {"op": "exec_script", "hardfork": "huyao", "script_hex": sb_call_native.to_hex()}))

    # Local storage & FindWithStart across Echidna (pre-Faun) / Faun / Huyao
    sb_local = (
        ScriptBuilder()
        .push_str("v2").push_str("ab_2").syscall("System.Storage.Local.Put")
        .push_str("v1").push_str("ab_1").syscall("System.Storage.Local.Put")
        .push_str("v1").push_str("ab_1").syscall("System.Storage.Local.Get")
        .pop_dummy if False else
        ScriptBuilder()
        .push_str("v2").push_str("ab_2").syscall("System.Storage.Local.Put")
        .push_str("v1").push_str("ab_1").syscall("System.Storage.Local.Put")
        .push_str("ab_1").syscall("System.Storage.Local.Get")
        .push_str("ab_1").syscall("System.Storage.Local.Delete")
        .push_str("ab_1").syscall("System.Storage.Local.Get")
        .push_int(0x04).push_str("ab_").syscall("System.Storage.Local.Find")
        .op("DUP").syscall("System.Iterator.Next").op("DROP")
        .syscall("System.Iterator.Value")
        .op("PUSH3").op("PACK")
        .op("RET")
    )
    for hf in ("echidna", "faun", "huyao"):
        cases.append((f"storage_local_{hf}", {"op": "exec_script", "hardfork": hf, "script_hex": sb_local.to_hex()}))

    sb_find_start = (
        ScriptBuilder()
        .push_str("v1").push_str("p_a").syscall("System.Storage.Local.Put")
        .push_str("v2").push_str("p_b").syscall("System.Storage.Local.Put")
        .push_str("v3").push_str("p_c").syscall("System.Storage.Local.Put")
        .push_int(0x04).push_str("p_a").push_str("p_").syscall("System.Storage.Local.FindWithStart")
        .op("DUP").syscall("System.Iterator.Next").op("DROP")
        .syscall("System.Iterator.Value")
        .op("RET")
    )
    for hf in ("faun", "huyao"):
        cases.append((f"storage_local_find_with_start_{hf}", {"op": "exec_script", "hardfork": hf, "script_hex": sb_find_start.to_hex()}))

    # AsReadOnly write rejection
    sb_readonly = (
        ScriptBuilder()
        .push_str("x").push_str("k")
        .syscall("System.Storage.GetContext").syscall("System.Storage.AsReadOnly")
        .syscall("System.Storage.Put")
        .op("RET")
    )
    cases.append(("storage_as_readonly_put_fault", {"op": "exec_script", "hardfork": "huyao", "script_hex": sb_readonly.to_hex()}))

    # CheckWitness across all WitnessScope modes + WitnessRules
    signer_acct = b"\x22" * 20
    other_acct = b"\x33" * 20
    grp_pub = p256_pubkey_compressed(88)
    for scope_name, scope_val, extra in [
        ("none", 0x00, {}),
        ("called_by_entry", 0x01, {}),
        ("global", 0x80, {}),
        ("custom_contract_miss", 0x10, {"allowed_contracts": [(b"\x44" * 20).hex()]}),
        ("custom_group_miss", 0x20, {"allowed_groups": [grp_pub.hex()]}),
        # WitnessRule: Allow + WitnessCondition::CalledByEntry (0x20)
        ("witness_rule_allow_entry", 0x40, {"rules_hex": ["0120"]}),
        # WitnessRule: Deny + WitnessCondition::Boolean(true) (0x00, 0x01)
        ("witness_rule_deny_true", 0x40, {"rules_hex": ["000001"]}),
    ]:
        sb_cw = (
            ScriptBuilder()
            .push_bytes(signer_acct).syscall("System.Runtime.CheckWitness")
            .push_bytes(other_acct).syscall("System.Runtime.CheckWitness")
            .op("PUSH2").op("PACK").op("RET")
        )
        signer_obj: dict[str, Any] = {"account": signer_acct.hex(), "scopes": scope_val}
        signer_obj.update(extra)
        cases.append((
            f"check_witness_{scope_name}",
            {
                "op": "exec_script",
                "hardfork": "huyao",
                "script_hex": sb_cw.to_hex(),
                "signers": [signer_obj],
            },
        ))

    cases.extend(parity_extended.build_full_syscall_cases(_extended_api(), hashes))

    for name, req in cases:
        compare_case("syscalls", name, req, cs, rs, failures)
    return len(cases)


def suite_natives(
    cs: Worker,
    rs: Worker,
    hashes: dict[str, bytes],
    failures: list[dict[str, Any]],
) -> int:
    cases: list[tuple[str, dict[str, Any]]] = []
    std_le = hashes["StdLib"]
    crypto_le = hashes["CryptoLib"]
    policy_le = hashes["PolicyContract"]
    neo_le = hashes["NeoToken"]
    gas_le = hashes["GasToken"]
    ledger_le = hashes["LedgerContract"]
    role_le = hashes["RoleManagement"]
    notary_le = hashes["Notary"]
    treasury_le = hashes["Treasury"]
    temp_le = hashes["TemporaryStorage"]
    cm_le = hashes["ContractManagement"]

    def call_nat(hf: str, contract_le: bytes, method: str, flags: int, args: list) -> dict[str, Any]:
        sb = ScriptBuilder().call_contract(contract_le, method, flags, args).op("RET")
        return {"op": "exec_script", "hardfork": hf, "script_hex": sb.to_hex()}

    # 1. StdLib across Basilisk / Echidna / Huyao
    for hf in ("pre_aspidochelone", "basilisk", "gorgon", "huyao"):
        cases.append((f"stdlib_strlen_emoji_{hf}", call_nat(hf, std_le, "strLen", CALL_ALL, [lambda s: s.push_str("A😀中")])))
        cases.append((f"stdlib_atoi_hex_{hf}", call_nat(hf, std_le, "atoi", CALL_ALL, [lambda s: s.push_str("ff"), lambda s: s.push_int(16)])))
        cases.append((f"stdlib_atoi_ws_{hf}", call_nat(hf, std_le, "atoi", CALL_ALL, [lambda s: s.push_str("  -42 "), lambda s: s.push_int(10)])))
        cases.append((f"stdlib_itoa_neg_{hf}", call_nat(hf, std_le, "itoa", CALL_ALL, [lambda s: s.push_int(-1), lambda s: s.push_int(16)])))
        cases.append((f"stdlib_json_deser_numstr_{hf}", call_nat(hf, std_le, "jsonDeserialize", CALL_ALL, [lambda s: s.push_str('{"x":"123456789012345678901234567890","n":1e17}')])))
        cases.append((f"stdlib_json_deser_comment_{hf}", call_nat(hf, std_le, "jsonDeserialize", CALL_ALL, [lambda s: s.push_str('/*c*/[1,//x\n2]')])))
        cases.append((f"stdlib_b64url_{hf}", call_nat(hf, std_le, "base64UrlEncode", CALL_ALL, [lambda s: s.push_bytes(b"\xfb\xff\xfe")])))
        cases.append((f"stdlib_split_empty_{hf}", call_nat(hf, std_le, "stringSplit", CALL_ALL, [lambda s: s.push_str("a,,b,"), lambda s: s.push_str(","), lambda s: s.op("PUSHT")])))
        cases.append((f"stdlib_memcmp_{hf}", call_nat(hf, std_le, "memoryCompare", CALL_ALL, [lambda s: s.push_bytes(b"abc"), lambda s: s.push_bytes(b"abd")])))
        cases.append((f"stdlib_memsearch_{hf}", call_nat(hf, std_le, "memorySearch", CALL_ALL, [lambda s: s.push_bytes(b"hello"), lambda s: s.push_bytes(b""), lambda s: s.push_int(2), lambda s: s.op("PUSHF")])))

    # 2. CryptoLib across Cockatrice / Echidna / Gorgon / Huyao / Iara
    for hf in ("cockatrice", "echidna", "gorgon", "huyao", "iara"):
        cases.append((f"cryptolib_sha256_{hf}", call_nat(hf, crypto_le, "sha256", CALL_ALL, [lambda s: s.push_bytes(b"neo")])))
        cases.append((f"cryptolib_keccak256_{hf}", call_nat(hf, crypto_le, "keccak256", CALL_ALL, [lambda s: s.push_bytes(b"neo")])))
        cases.append((f"cryptolib_murmur32_{hf}", call_nat(hf, crypto_le, "murmur32", CALL_ALL, [lambda s: s.push_bytes(b"neo"), lambda s: s.push_int(42)])))
        g2_inf = bytes([0xC0]) + bytes(95)
        cases.append((f"cryptolib_bls_g2_id_{hf}", call_nat(hf, crypto_le, "bls12381Deserialize", CALL_ALL, [lambda s: s.push_bytes(g2_inf)])))

    # 3. Read queries on NeoToken, GasToken, PolicyContract, LedgerContract, RoleManagement, Oracle, Notary, Treasury, ContractManagement
    for hf in ("huyao", "iara"):
        cases.append((f"neo_totalsupply_{hf}", call_nat(hf, neo_le, "totalSupply", CALL_ALL, [])))
        cases.append((f"neo_getcommittee_{hf}", call_nat(hf, neo_le, "getCommittee", CALL_ALL, [])))
        cases.append((f"neo_getvalidators_{hf}", call_nat(hf, neo_le, "getNextBlockValidators", CALL_ALL, [])))
        cases.append((f"neo_getcandidates_{hf}", call_nat(hf, neo_le, "getCandidates", CALL_ALL, [])))
        cases.append((f"gas_totalsupply_{hf}", call_nat(hf, gas_le, "totalSupply", CALL_ALL, [])))
        cases.append((f"policy_getfee_{hf}", call_nat(hf, policy_le, "getFeePerByte", CALL_ALL, [])))
        cases.append((f"policy_getexecfactor_{hf}", call_nat(hf, policy_le, "getExecFeeFactor", CALL_ALL, [])))
        cases.append((f"policy_gethf_{hf}", call_nat(hf, policy_le, "getHardforkActivationHeight", CALL_ALL, [lambda s: s.push_str("Iara")])))
        cases.append((f"policy_gethf_bad_{hf}", call_nat(hf, policy_le, "getHardforkActivationHeight", CALL_ALL, [lambda s: s.push_str("Huyao")])))
        cases.append((f"ledger_curidx_{hf}", call_nat(hf, ledger_le, "currentIndex", CALL_ALL, [])))
        cases.append((f"ledger_curhash_{hf}", call_nat(hf, ledger_le, "currentHash", CALL_ALL, [])))
        cases.append((f"role_get_{hf}", call_nat(hf, role_le, "getDesignatedByRole", CALL_ALL, [lambda s: s.push_int(4), lambda s: s.push_int(0)])))
        cases.append((f"oracle_getprice_{hf}", call_nat(hf, hashes["OracleContract"], "getPrice", CALL_ALL, [])))
        cases.append((f"notary_getdelta_{hf}", call_nat(hf, notary_le, "getMaxNotValidBeforeDelta", CALL_ALL, [])))
        cases.append((f"treasury_verify_{hf}", call_nat(hf, treasury_le, "verify", CALL_ALL, [])))
        cases.append((f"cm_getcontract_neo_{hf}", call_nat(hf, cm_le, "getContract", CALL_ALL, [lambda s: s.push_bytes(neo_le)])))
        cases.append((f"cm_getminfee_{hf}", call_nat(hf, cm_le, "getMinimumDeploymentFee", CALL_ALL, [])))

    # 4. TemporaryStorage put/get/getExpiration/find/renew/delete under Huyao
    sb_temp = (
        ScriptBuilder()
        .call_contract(temp_le, "put", CALL_ALL, [lambda s: s.push_bytes(b"k1"), lambda s: s.push_bytes(b"v1"), lambda s: s.push_int(1_700_000_060_000)])
        .op("DROP")
        .call_contract(temp_le, "get", CALL_ALL, [lambda s: s.push_bytes(b"k1")])
        .call_contract(temp_le, "getExpiration", CALL_ALL, [lambda s: s.push_bytes(b"k1")])
        .call_contract(temp_le, "renew", CALL_ALL, [lambda s: s.push_bytes(b"k1"), lambda s: s.push_int(1_700_000_120_000)])
        .call_contract(temp_le, "getExpiration", CALL_ALL, [lambda s: s.push_bytes(b"k1")])
        .call_contract(temp_le, "delete", CALL_ALL, [lambda s: s.push_bytes(b"k1")])
        .op("DROP")
        .call_contract(temp_le, "get", CALL_ALL, [lambda s: s.push_bytes(b"k1")])
        .op("PUSH5").op("PACK")
        .op("RET")
    )
    cases.append((
        "temp_storage_lifecycle_huyao",
        {"op": "exec_script", "hardfork": "huyao", "script_hex": sb_temp.to_hex()},
    ))

    # 5. Extended CryptoLib: ECDsa (secp256r1 SHA256/Keccak256, compressed/uncompressed), ripemd160, BLS add/mul/equal/pairing/serialize
    ec_priv = 0x55AA112233445566778899AABBCCDDEEFF00112233445566778899AABBCCDDEE
    ec_pub_comp = p256_pubkey_compressed(ec_priv)
    ec_pub_uncomp = p256_pubkey_uncompressed(ec_priv)
    ec_msg = b"neo-v3.11.3-ecdsa-parity"
    ec_sig_sha256 = p256_sign_deterministic(ec_priv, hashlib.sha256(ec_msg).digest(), 0x777)
    bad_sig = bytearray(ec_sig_sha256)
    bad_sig[-1] ^= 0xFF

    for hf in ("echidna", "gorgon", "huyao"):
        cases.append((f"cryptolib_ripemd160_{hf}", call_nat(hf, crypto_le, "ripemd160", CALL_ALL, [lambda s: s.push_bytes(b"neo")])))
        cases.append((f"cryptolib_ecdsa_r1_sha256_ok_{hf}", call_nat(hf, crypto_le, "verifyWithECDsa", CALL_ALL, [lambda s: s.push_bytes(ec_msg), lambda s: s.push_bytes(ec_pub_comp), lambda s: s.push_bytes(ec_sig_sha256), lambda s: s.push_int(23)])))
        cases.append((f"cryptolib_ecdsa_r1_uncomp_ok_{hf}", call_nat(hf, crypto_le, "verifyWithECDsa", CALL_ALL, [lambda s: s.push_bytes(ec_msg), lambda s: s.push_bytes(ec_pub_uncomp), lambda s: s.push_bytes(ec_sig_sha256), lambda s: s.push_int(23)])))
        cases.append((f"cryptolib_ecdsa_r1_bad_{hf}", call_nat(hf, crypto_le, "verifyWithECDsa", CALL_ALL, [lambda s: s.push_bytes(ec_msg), lambda s: s.push_bytes(ec_pub_comp), lambda s: s.push_bytes(bytes(bad_sig)), lambda s: s.push_int(23)])))
        # Invalid Ed25519 signature + zero pubkey across gorgon/huyao
        cases.append((f"cryptolib_ed25519_invalid_{hf}", call_nat(hf, crypto_le, "verifyWithEd25519", CALL_ALL, [lambda s: s.push_bytes(ec_msg), lambda s: s.push_bytes(b"\x01" * 32), lambda s: s.push_bytes(b"\x02" * 64)])))
        # Invalid recoverSecp256K1 cleanly rejects
        cases.append((f"cryptolib_recover_k1_bad_{hf}", call_nat(hf, crypto_le, "recoverSecp256K1", CALL_ALL, [lambda s: s.push_bytes(b"\x11" * 32), lambda s: s.push_bytes(b"\x22" * 64)])))

    # BLS12-381 Add / Mul / Equal / Pairing / Serialize on identity elements (G1 inf = 0xC0 + 47x0, G2 inf = 0xC0 + 95x0)
    g1_inf = bytes([0xC0]) + bytes(47)
    g2_inf = bytes([0xC0]) + bytes(95)
    for hf in ("huyao", "iara"):
        sb_bls_ok = (
            ScriptBuilder()
            .op("INITSLOT", bytes([3, 0]))
            .call_contract(crypto_le, "bls12381Deserialize", CALL_ALL, [lambda s: s.push_bytes(g1_inf)]).op("STLOC0")
            .call_contract(crypto_le, "bls12381Deserialize", CALL_ALL, [lambda s: s.push_bytes(g2_inf)]).op("STLOC1")
            .call_contract(crypto_le, "bls12381Pairing", CALL_ALL, [lambda s: s.op("LDLOC0"), lambda s: s.op("LDLOC1")]).op("STLOC2")
            .call_contract(crypto_le, "bls12381Add", CALL_ALL, [lambda s: s.op("LDLOC0"), lambda s: s.op("LDLOC0")])
            .op("STLOC0")
            .call_contract(crypto_le, "bls12381Serialize", CALL_ALL, [lambda s: s.op("LDLOC0")])
            .call_contract(crypto_le, "bls12381Serialize", CALL_ALL, [lambda s: s.op("LDLOC2")])
            .call_contract(crypto_le, "bls12381Mul", CALL_ALL, [lambda s: s.op("LDLOC1"), lambda s: s.push_int(5), lambda s: s.op("PUSHT")])
            .op("LDLOC1").op("SWAP")  # [g2, mul(g2,5,true)]
            .op("PUSH2").op("PACK")
            .call_contract(crypto_le, "bls12381Equal", CALL_ALL, [lambda s: s.op("LDLOC1"), lambda s: s.op("LDLOC1")])
            .op("NIP")  # keep serialized g1, serialized gt, bool
            .op("PUSH3").op("PACK")
            .op("RET")
        )
        cases.append((f"cryptolib_bls_ops_{hf}", {"op": "exec_script", "hardfork": hf, "script_hex": sb_bls_ok.to_hex()}))

    # 6. Extended StdLib: serialize/deserialize roundtrip, jsonSerialize, base58/base64/hex roundtrip
    sb_ser_ok = (
        ScriptBuilder()
        .op("INITSLOT", bytes([1, 0]))
        .call_contract(std_le, "serialize", CALL_ALL, [lambda s: s.push_int(123).push_str("xy").op("PUSH2").op("PACK")])
        .op("DUP").op("STLOC0")
        .call_contract(std_le, "deserialize", CALL_ALL, [lambda s: s.op("LDLOC0")])
        .call_contract(std_le, "jsonSerialize", CALL_ALL, [lambda s: s.push_str("hi").push_int(9).op("PUSH2").op("PACK")])
        .call_contract(std_le, "base58CheckEncode", CALL_ALL, [lambda s: s.push_bytes(b"neo3")])
        .call_contract(std_le, "hexEncode", CALL_ALL, [lambda s: s.push_bytes(b"\x01\xfe\xa0")])
        .call_contract(std_le, "hexDecode", CALL_ALL, [lambda s: s.push_str("01fea0")])
        .op("PUSH5").op("PACK")
        .op("RET")
    )
    cases.append(("stdlib_codec_suite_huyao", {"op": "exec_script", "hardfork": "huyao", "script_hex": sb_ser_ok.to_hex()}))

    cases.extend(parity_extended.build_full_native_cases(_extended_api(), hashes))

    for name, req in cases:
        compare_case("natives", name, req, cs, rs, failures)
    return len(cases)


def suite_manifest_codec(cs: Worker, rs: Worker, failures: list[dict[str, Any]]) -> int:
    cases: list[tuple[str, dict[str, Any]]] = []

    base_manifest = {
        "name": "ParitySample",
        "groups": [],
        "features": {},
        "supportedstandards": ["NEP-17"],
        "abi": {
            "methods": [{
                "name": "main",
                "parameters": [{"name": "a", "type": "Integer"}],
                "returntype": "Void",
                "offset": 0,
                "safe": True,
            }],
            "events": [],
        },
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": "*",
        "extra": None,
    }

    extra_raws = [
        ("manifest_null_extra", json.dumps(base_manifest).encode()),
        ("manifest_extra_edge_nums", b'{"name":"Sample","groups":[],"features":{},"supportedstandards":[],"abi":{"methods":[{"name":"main","parameters":[],"returntype":"Void","offset":0,"safe":true}],"events":[]},"permissions":[{"contract":"*","methods":"*"}],"trusts":"*","extra":{"a":9223372036854775808,"b":100000000000000000,"c":-0,"d":0.00001,"e":1e20,"s":"a<b\\"&\\u000a"}}'),
        ("manifest_dup_method_same_arity", b'{"name":"Sample","groups":[],"features":{},"supportedstandards":[],"abi":{"methods":[{"name":"m","parameters":[{"name":"a","type":"Integer"}],"returntype":"Void","offset":0,"safe":true},{"name":"m","parameters":[{"name":"b","type":"String"}],"returntype":"Void","offset":5,"safe":true}],"events":[]},"permissions":[],"trusts":[],"extra":null}'),
        ("manifest_nonempty_features_invalid", b'{"name":"Sample","groups":[],"features":{"storage":true},"supportedstandards":[],"abi":{"methods":[{"name":"m","parameters":[],"returntype":"Void","offset":0,"safe":true}],"events":[]},"permissions":[],"trusts":[],"extra":null}'),
        ("manifest_missing_trusts_invalid", b'{"name":"Sample","groups":[],"features":{},"supportedstandards":[],"abi":{"methods":[{"name":"m","parameters":[],"returntype":"Void","offset":0,"safe":true}],"events":[]},"permissions":[],"extra":null}'),
    ]
    for name, raw in extra_raws:
        cases.append((name, {"op": "parse_manifest", "manifest_hex": raw.hex()}))

    # Signer edge cases: compressed, valid uncompressed 65B, off-curve uncompressed 65B
    valid_comp = p256_pubkey_compressed(77)
    valid_uncomp = p256_pubkey_uncompressed(77)
    off_curve = b"\x04" + valid_comp[1:] + (b"\x00" * 32)
    acct20 = b"\x33" * 20

    def mk_signer_rule(cond_type: int, group_bytes: bytes) -> bytes:
        buf = bytearray(acct20)
        buf.append(0x80)  # WitnessRules
        buf.extend(write_var_int(1))
        buf.append(0x01)  # Allow
        buf.append(cond_type)
        buf.extend(group_bytes)
        return bytes(buf)

    cases.append(("signer_group_compressed", {"op": "verify_signer", "signer_hex": mk_signer_rule(0x19, valid_comp).hex()}))
    cases.append(("signer_group_uncompressed_valid", {"op": "verify_signer", "signer_hex": mk_signer_rule(0x19, valid_uncomp).hex()}))
    cases.append(("signer_group_uncompressed_offcurve", {"op": "verify_signer", "signer_hex": mk_signer_rule(0x19, off_curve).hex()}))
    cases.append(("signer_calledbygroup_uncompressed_offcurve", {"op": "verify_signer", "signer_hex": mk_signer_rule(0x29, off_curve).hex()}))

    # Transactions: valid single-sig, bad single-sig, valid 1-of-128 PUSHINT8(0x80) multisig, expired, blocked signer
    tx_ok, acct_ok = build_single_sig_tx_bytes(55, valid_until=100, valid_sig=True)
    tx_bad, acct_bad = build_single_sig_tx_bytes(55, valid_until=100, valid_sig=False)
    tx_exp, _ = build_single_sig_tx_bytes(55, valid_until=0, valid_sig=True)
    tx_128, acct_128 = build_multisig_tx_bytes(
        1, 128, [1000 + i for i in range(128)], valid_until=100, use_pushint8_for_n=True, valid_sigs=True
    )

    cases.append((
        "tx_single_sig_valid_funded",
        {
            "op": "verify_tx",
            "hardfork": "huyao",
            "tx_hex": tx_ok.hex(),
            "gas_balances": [{"account": acct_ok.hex(), "amount": "5000000000"}],
        },
    ))
    cases.append((
        "tx_single_sig_invalid_sig",
        {
            "op": "verify_tx",
            "hardfork": "huyao",
            "tx_hex": tx_bad.hex(),
            "gas_balances": [{"account": acct_bad.hex(), "amount": "5000000000"}],
        },
    ))
    cases.append((
        "tx_single_sig_insufficient_funds",
        {
            "op": "verify_tx",
            "hardfork": "huyao",
            "tx_hex": tx_ok.hex(),
            "gas_balances": [{"account": acct_ok.hex(), "amount": "100"}],
        },
    ))
    cases.append((
        "tx_single_sig_expired",
        {
            "op": "verify_tx",
            "hardfork": "huyao",
            "tx_hex": tx_exp.hex(),
            "gas_balances": [{"account": acct_ok.hex(), "amount": "5000000000"}],
        },
    ))
    cases.append((
        "tx_single_sig_blocked",
        {
            "op": "verify_tx",
            "hardfork": "huyao",
            "tx_hex": tx_ok.hex(),
            "gas_balances": [{"account": acct_ok.hex(), "amount": "5000000000"}],
            "blocked_accounts": [acct_ok.hex()],
        },
    ))
    cases.append((
        "tx_multisig_1_of_128_pushint8_0x80",
        {
            "op": "verify_tx",
            "hardfork": "huyao",
            "tx_hex": tx_128.hex(),
            "gas_balances": [{"account": acct_128.hex(), "amount": "5000000000"}],
        },
    ))

    for name, req in cases:
        compare_case("manifest-codec", name, req, cs, rs, failures)
    return len(cases)


def suite_block_persist(
    cs: Worker,
    rs: Worker,
    hashes: dict[str, bytes],
    failures: list[dict[str, Any]],
) -> int:
    cases: list[tuple[str, dict[str, Any], list[str]]] = []
    gas_le = hashes["GasToken"]
    neo_le = hashes["NeoToken"]
    cm_le = hashes["ContractManagement"]
    notary_le = hashes["Notary"]
    policy_le = hashes["PolicyContract"]
    role_le = hashes["RoleManagement"]
    acct1 = b"\x11" * 20
    acct2 = b"\x22" * 20

    # 1. Empty block 1 across key hardfork eras (checks MPT state_root + full storage)
    for hf in ("pre_aspidochelone", "echidna", "faun", "gorgon", "huyao", "iara"):
        cases.append((
            f"block1_empty_{hf}",
            {"op": "exec_block", "hardfork": hf, "block_index": 1, "txs": []},
            [],
        ))

    # 2. Valid GAS transfer tx in block 1 (balances, total supply, primary net fee, HALT tx state, MPT state_root)
    sb_transfer = (
        ScriptBuilder()
        .call_contract(
            gas_le,
            "transfer",
            CALL_ALL,
            [
                lambda s: s.push_bytes(acct1),
                lambda s: s.push_bytes(acct2),
                lambda s: s.push_int(1_234_567),
                lambda s: s.op("PUSHNULL"),
            ],
        )
        .op("ASSERT")
        .op("RET")
    )
    tx_transfer = build_app_tx_bytes(acct1, sb_transfer.to_bytes(), sys_fee=10_000_000, net_fee=500_000, nonce=1)
    for hf in ("faun", "huyao"):
        cases.append((
            f"block1_gas_transfer_{hf}",
            {
                "op": "exec_block",
                "hardfork": hf,
                "block_index": 1,
                "txs": [tx_transfer.hex()],
                "gas_balances": [{"account": acct1.hex(), "amount": "5000000000"}],
            },
            ["HALT"],
        ))

    # 3. Faulting tx + rollback check (Huyao records FAULT in TransactionState; pre-Huyao records NONE)
    sb_fault = (
        ScriptBuilder()
        .call_contract(
            gas_le,
            "transfer",
            CALL_ALL,
            [
                lambda s: s.push_bytes(acct1),
                lambda s: s.push_bytes(acct2),
                lambda s: s.push_int(999_999),
                lambda s: s.op("PUSHNULL"),
            ],
        )
        .op("DROP")
        .op("ABORT")
    )
    tx_fault = build_app_tx_bytes(acct1, sb_fault.to_bytes(), sys_fee=10_000_000, net_fee=500_000, nonce=2)
    for hf in ("gorgon", "huyao"):
        cases.append((
            f"block1_tx_fault_rollback_{hf}",
            {
                "op": "exec_block",
                "hardfork": hf,
                "block_index": 1,
                "txs": [tx_fault.hex()],
                "gas_balances": [{"account": acct1.hex(), "amount": "5000000000"}],
            },
            ["FAULT"],
        ))

    # 4. Conflicts attribute tx (checks canonical ConflictStub encoding & keys)
    tx_conflicts = build_app_tx_bytes(
        acct1,
        ScriptBuilder().op("RET").to_bytes(),
        sys_fee=5_000_000,
        net_fee=500_000,
        nonce=3,
        conflicts_hashes=[b"\xAB" * 32],
    )
    cases.append((
        "block1_tx_conflicts_huyao",
        {
            "op": "exec_block",
            "hardfork": "huyao",
            "block_index": 1,
            "txs": [tx_conflicts.hex()],
            "gas_balances": [{"account": acct1.hex(), "amount": "5000000000"}],
        },
        ["HALT"],
    ))

    # 5. Deployed contract lifecycle: deploy -> putVal -> update / destroy across Faun/Gorgon/Huyao
    c_put_sb = (
        ScriptBuilder()
        .op("INITSLOT", bytes([0, 2]))
        .op("LDARG1").op("LDARG0")
        .syscall("System.Storage.GetContext")
        .syscall("System.Storage.Put")
        .push_str("ok").push_int(1).op("PACK")
        .push_str("Put")
        .syscall("System.Runtime.Notify")
        .op("RET")
    )
    destroy_offset = len(c_put_sb.buf)
    c_destroy_sb = (
        ScriptBuilder()
        .call_contract(cm_le, "destroy", CALL_ALL, [])
        .op("DROP")
        .op("RET")
    )
    update_offset = destroy_offset + len(c_destroy_sb.buf)
    c_update_sb = (
        ScriptBuilder()
        .op("INITSLOT", bytes([0, 2]))
        .call_contract(cm_le, "update", CALL_ALL, [lambda s: s.op("LDARG0"), lambda s: s.op("LDARG1")])
        .op("DROP")
        .op("RET")
    )
    c_full_sb = (
        ScriptBuilder()
        .raw(c_put_sb.to_bytes())
        .raw(c_destroy_sb.to_bytes())
        .raw(c_update_sb.to_bytes())
    )
    record_script(c_full_sb.to_bytes().hex())
    nef_bytes = build_nef3(c_full_sb.to_bytes())
    manifest_obj = {
        "name": "ParitySampleContract",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [
                {
                    "name": "putVal",
                    "parameters": [
                        {"name": "key", "type": "ByteArray"},
                        {"name": "val", "type": "ByteArray"},
                    ],
                    "returntype": "Void",
                    "offset": 0,
                    "safe": False,
                },
                {
                    "name": "doDestroy",
                    "parameters": [],
                    "returntype": "Void",
                    "offset": destroy_offset,
                    "safe": False,
                },
                {
                    "name": "doUpdate",
                    "parameters": [
                        {"name": "nef", "type": "ByteArray"},
                        {"name": "manifest", "type": "String"},
                    ],
                    "returntype": "Void",
                    "offset": update_offset,
                    "safe": False,
                },
            ],
            "events": [
                {
                    "name": "Put",
                    "parameters": [{"name": "v", "type": "String"}],
                }
            ],
        },
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": [],
        "extra": None,
    }
    manifest_str = json.dumps(manifest_obj, separators=(",", ":"))
    v2_code = ScriptBuilder().op("NOP").raw(c_put_sb.to_bytes()).op("RET").to_bytes()
    record_script(v2_code.hex())
    nef_v2_bytes = build_nef3(v2_code)
    manifest_v2_obj = json.loads(manifest_str)
    manifest_v2_obj["abi"]["methods"] = [{
        "name": "putVal",
        "parameters": [
            {"name": "key", "type": "ByteArray"},
            {"name": "val", "type": "ByteArray"},
        ],
        "returntype": "Void",
        "offset": 1,
        "safe": False,
    }]
    manifest_v2_str = json.dumps(manifest_v2_obj, separators=(",", ":"))

    sb_deploy_and_put = (
        ScriptBuilder()
        .op("INITSLOT", bytes([1, 0]))
        .call_contract(
            cm_le,
            "deploy",
            CALL_ALL,
            [lambda s: s.push_bytes(nef_bytes), lambda s: s.push_str(manifest_str)],
        )
        .push_int(2).op("PICKITEM").op("STLOC0")
        .push_str("v_hello").push_str("k_hello").push_int(2).op("PACK")
        .push_int(CALL_ALL).push_str("putVal").op("LDLOC0").syscall("System.Contract.Call")
        .op("DROP")
        .op("RET")
    )
    sb_deploy_and_destroy = (
        ScriptBuilder()
        .op("INITSLOT", bytes([1, 0]))
        .call_contract(
            cm_le,
            "deploy",
            CALL_ALL,
            [lambda s: s.push_bytes(nef_bytes), lambda s: s.push_str(manifest_str)],
        )
        .push_int(2).op("PICKITEM").op("STLOC0")
        .push_str("v_hello").push_str("k_hello").push_int(2).op("PACK")
        .push_int(CALL_ALL).push_str("putVal").op("LDLOC0").syscall("System.Contract.Call")
        .op("DROP")
        .op("NEWARRAY0").push_int(CALL_ALL).push_str("doDestroy").op("LDLOC0").syscall("System.Contract.Call")
        .op("DROP")
        .op("RET")
    )
    sb_deploy_and_update = (
        ScriptBuilder()
        .op("INITSLOT", bytes([1, 0]))
        .call_contract(
            cm_le,
            "deploy",
            CALL_ALL,
            [lambda s: s.push_bytes(nef_bytes), lambda s: s.push_str(manifest_str)],
        )
        .push_int(2).op("PICKITEM").op("STLOC0")
        .push_str("v_keep").push_str("k_keep").push_int(2).op("PACK")
        .push_int(CALL_ALL).push_str("putVal").op("LDLOC0").syscall("System.Contract.Call")
        .op("DROP")
        .push_str(manifest_v2_str).push_bytes(nef_v2_bytes).push_int(2).op("PACK")
        .push_int(CALL_ALL).push_str("doUpdate").op("LDLOC0").syscall("System.Contract.Call")
        .op("DROP")
        .op("RET")
    )
    tx_dep_put = build_app_tx_bytes(acct1, sb_deploy_and_put.to_bytes(), sys_fee=1_500_000_000, net_fee=500_000, nonce=4, scopes=0x80)
    tx_dep_del = build_app_tx_bytes(acct1, sb_deploy_and_destroy.to_bytes(), sys_fee=1_500_000_000, net_fee=500_000, nonce=5, scopes=0x80)
    tx_dep_upd = build_app_tx_bytes(acct1, sb_deploy_and_update.to_bytes(), sys_fee=2_000_000_000, net_fee=500_000, nonce=8, scopes=0x80)
    cases.append((
        "block1_contract_deploy_and_put_huyao",
        {
            "op": "exec_block",
            "hardfork": "huyao",
            "block_index": 1,
            "txs": [tx_dep_put.hex()],
            "gas_balances": [{"account": acct1.hex(), "amount": "5000000000"}],
        },
        ["HALT"],
    ))
    cases.append((
        "block1_contract_update_huyao",
        {
            "op": "exec_block",
            "hardfork": "huyao",
            "block_index": 1,
            "txs": [tx_dep_upd.hex()],
            "gas_balances": [{"account": acct1.hex(), "amount": "5000000000"}],
        },
        ["HALT"],
    ))
    for hf in ("faun", "gorgon", "huyao"):
        cases.append((
            f"block1_contract_deploy_and_destroy_{hf}",
            {
                "op": "exec_block",
                "hardfork": hf,
                "block_index": 1,
                "txs": [tx_dep_del.hex()],
                "gas_balances": [{"account": acct1.hex(), "amount": "5000000000"}],
            },
            ["HALT"],
        ))

    # 6. Notary deposit (via GAS transfer with [toAccount, till]) -> lockDepositUntil -> withdraw
    sb_notary = (
        ScriptBuilder()
        .call_contract(
            gas_le,
            "transfer",
            CALL_ALL,
            [
                lambda s: s.push_bytes(acct1),
                lambda s: s.push_bytes(notary_le),
                lambda s: s.push_int(1_000_000_000),
                lambda s: s.push_int(20).push_bytes(acct1).push_int(2).op("PACK"),
            ],
        )
        .op("ASSERT")
        .call_contract(notary_le, "lockDepositUntil", CALL_ALL, [lambda s: s.push_bytes(acct1), lambda s: s.push_int(30)])
        .op("ASSERT")
        .call_contract(notary_le, "withdraw", CALL_ALL, [lambda s: s.push_bytes(acct1), lambda s: s.push_bytes(acct2)])
        .op("PUSHF").op("EQUAL").op("ASSERT")
        .op("RET")
    )
    tx_notary = build_app_tx_bytes(acct1, sb_notary.to_bytes(), sys_fee=100_000_000, net_fee=500_000, nonce=6, scopes=0x80)
    cases.append((
        "block1_notary_deposit_lock_huyao",
        {
            "op": "exec_block",
            "hardfork": "huyao",
            "block_index": 1,
            "txs": [tx_notary.hex()],
            "gas_balances": [{"account": acct1.hex(), "amount": "5000000000"}],
        },
        ["HALT"],
    ))

    # 7. NeoToken registerCandidate -> vote -> transfer -> unclaimedGas (using cand_pub's standard signature account)
    cand_pub = p256_pubkey_compressed(9001)
    cand_acct = hash160(ScriptBuilder().push_bytes(cand_pub).syscall("System.Crypto.CheckSig").to_bytes())
    sb_neo = (
        ScriptBuilder()
        .call_contract(neo_le, "registerCandidate", CALL_ALL, [lambda s: s.push_bytes(cand_pub)])
        .op("ASSERT")
        .call_contract(neo_le, "vote", CALL_ALL, [lambda s: s.push_bytes(cand_acct), lambda s: s.push_bytes(cand_pub)])
        .op("ASSERT")
        .call_contract(
            neo_le,
            "transfer",
            CALL_ALL,
            [lambda s: s.push_bytes(cand_acct), lambda s: s.push_bytes(acct2), lambda s: s.push_int(25), lambda s: s.op("PUSHNULL")],
        )
        .op("ASSERT")
        .call_contract(neo_le, "unclaimedGas", CALL_ALL, [lambda s: s.push_bytes(cand_acct), lambda s: s.push_int(1)])
        .op("DROP")
        .op("RET")
    )
    tx_neo = build_app_tx_bytes(cand_acct, sb_neo.to_bytes(), sys_fee=200_000_000_000, net_fee=500_000, nonce=7, scopes=0x80)
    cases.append((
        "block1_neo_register_vote_transfer_huyao",
        {
            "op": "exec_block",
            "hardfork": "huyao",
            "block_index": 1,
            "txs": [tx_neo.hex()],
            "gas_balances": [{"account": cand_acct.hex(), "amount": "500000000000"}],
            "neo_balances": [{"account": cand_acct.hex(), "amount": "100"}],
        },
        ["HALT"],
    ))

    # 8. Committee governance: PolicyContract + RoleManagement.designateAsRole
    # Neo ECPoint.CompareTo compares X coordinate (bytes[1:]) first, then Y parity (bytes[0]).
    committee_pubs = sorted([
        bytes.fromhex("03b209fd4f53a7170ea4444e0cb0a6bb6a53c2bd016926989cf85f9b0fba17a70c"),
        bytes.fromhex("02df48f60e8f3e01c48ff40b9b7f1310d7a8b2a193188befe1c2e3df740e895093"),
        bytes.fromhex("03b8d9d5771d8f513aa0869b9cc8d50986403b78c6da36890638c3d46a5adce04a"),
        bytes.fromhex("02ca0e27697b9c248f6f16e085fd0061e26f44da85b58ee835c110caa5ec3ba554"),
        bytes.fromhex("024c7b7fb6c310fccf1ba33b082519d82964ea93868d676662d4a59ad548df0e7d"),
        bytes.fromhex("02aaec38470f6aad0042c6e877cfd8087d2676b0f516fddd362801b9bd3936399e"),
        bytes.fromhex("02486fd15702c4490a26703112a5cc1d0923fd697a33406bd5a1c00e0013b09a70"),
    ], key=lambda pk: (pk[1:], pk[0]))
    comm_ver = ScriptBuilder().push_int(4)
    for pk in committee_pubs:
        comm_ver.push_bytes(pk)
    comm_ver.push_int(7).syscall("System.Crypto.CheckMultisig")
    committee_acct = hash160(comm_ver.to_bytes())

    sb_committee = (
        ScriptBuilder()
        .call_contract(policy_le, "setFeePerByte", CALL_ALL, [lambda s: s.push_int(2000)]).op("DROP")
        .call_contract(policy_le, "setExecFeeFactor", CALL_ALL, [lambda s: s.push_int(60)]).op("DROP")
        .call_contract(policy_le, "blockAccount", CALL_ALL, [lambda s: s.push_bytes(acct2)]).op("ASSERT")
        .call_contract(policy_le, "unblockAccount", CALL_ALL, [lambda s: s.push_bytes(acct2)]).op("ASSERT")
        .call_contract(policy_le, "blockAccount", CALL_ALL, [lambda s: s.push_bytes(acct2)]).op("ASSERT")
        .call_contract(
            role_le,
            "designateAsRole",
            CALL_ALL,
            [lambda s: s.push_int(8), lambda s: s.push_bytes(cand_pub).op("PUSH1").op("PACK")],
        ).op("DROP")
        .op("RET")
    )
    tx_committee = build_app_tx_bytes(committee_acct, sb_committee.to_bytes(), sys_fee=500_000_000, net_fee=500_000, nonce=9, scopes=0x80)
    cases.append((
        "block1_policy_and_role_committee_huyao",
        {
            "op": "exec_block",
            "hardfork": "huyao",
            "block_index": 1,
            "txs": [tx_committee.hex()],
            "gas_balances": [{"account": committee_acct.hex(), "amount": "50000000000"}],
        },
        ["HALT"],
    ))

    for name, req, exp_states in cases:
        compare_case("block-persist", name, req, cs, rs, failures, expected_tx_states=exp_states)
    return len(cases)


def suite_hardfork_matrix(
    cs: Worker,
    rs: Worker,
    hashes: dict[str, bytes],
    failures: list[dict[str, Any]],
    *,
    seeds_checked: bool = False,
) -> int:
    """Run each distinct opcode, syscall and native invocation at all ten fork levels."""
    # Build the inputs independently of previous suites. Only the fork field
    # varies in a row. Signers, gas and any other inputs distinguish rows.
    cases: dict[str, dict[str, Any]] = {}

    class Collector:
        def call(self, payload: dict[str, Any]) -> dict[str, Any]:
            if payload.get("op") == "exec_script":
                params = {k: v for k, v in payload.items() if k != "hardfork"}
                cases.setdefault(json.dumps(params, sort_keys=True), payload)
            return {}

    recorder = Collector()
    scratch: list[dict[str, Any]] = []
    suite_opcodes(recorder, recorder, scratch)
    suite_syscalls(recorder, recorder, hashes, scratch)
    suite_natives(recorder, recorder, hashes, scratch)
    if not cases:
        raise RuntimeError("hardfork-matrix collected no exec_script cases")

    total = 0
    for idx, req in enumerate(cases.values()):
        for hf in ALL_HARDFORKS:
            if seeds_checked and req.get("hardfork") == hf:
                continue
            alt = {**req, "hardfork": hf}
            compare_case("hardfork-matrix", f"hfm_{idx}_{hf}", alt, cs, rs, failures)
            total += 1
    return total


def suite_fuzz(
    cs: Worker,
    rs: Worker,
    hashes: dict[str, bytes],
    fuzz_count: int,
    seed: int,
    failures: list[dict[str, Any]],
) -> int:
    rng = random.Random(seed)
    std_le = hashes["StdLib"]

    for i in range(fuzz_count):
        kind = i % 9
        hf = rng.choice(["faun", "gorgon", "huyao"])
        if kind == 0:
            # Random arithmetic / bitwise / compound / MODMUL-MODPOW / CONVERT program
            sb = ScriptBuilder()
            depth = 0
            for _ in range(rng.randint(4, 18)):
                choice = rng.randint(0, 9)
                if choice <= 2 or depth < 2:
                    v = rng.choice([0, 1, -1, 2, -2, 7, 127, -128, (1 << 63) - 1, -(1 << 63), (1 << 200) - 1, rng.randint(-1000, 1000)])
                    sb.push_int(v)
                    depth += 1
                elif choice == 3 and depth >= 2:
                    op_name = rng.choice(["ADD", "SUB", "MUL", "DIV", "MOD", "AND", "OR", "XOR", "MIN", "MAX", "NUMEQUAL", "LT", "GT", "EQUAL"])
                    sb.op(op_name)
                    depth -= 1
                elif choice == 4 and depth >= 1:
                    op_name = rng.choice(["INC", "DEC", "ABS", "NEGATE", "SIGN", "INVERT", "NZ", "NOT", "SQRT"])
                    sb.op(op_name)
                elif choice == 5 and depth >= 2:
                    sb.push_int(rng.choice([0, 1, 7, 65, -1, 257]))
                    sb.op(rng.choice(["SHL", "SHR", "POW"]))
                    depth -= 1
                elif choice == 6 and depth >= 3:
                    sb.op(rng.choice(["MODMUL", "MODPOW", "WITHIN"]))
                    depth -= 2
                elif choice == 7 and depth >= 1:
                    dst = rng.choice([0x20, 0x21, 0x28, 0x30, 0x40, 0x41])
                    sb.op("CONVERT", bytes([dst]))
                elif choice == 8 and depth >= 2:
                    sb.push_int(rng.choice([1, 2]))
                    sb.op(rng.choice(["PACK", "PACKSTRUCT", "REVERSEITEMS"]) if False else rng.choice(["PACK", "PACKSTRUCT"]))
                    depth = max(1, depth - 1)
                else:
                    sb.op("NEWMAP").op("SIZE")
                    depth += 1
            sb.op("RET")
            req = {"op": "exec_script", "hardfork": hf, "script_hex": sb.to_hex()}
            compare_case("fuzz", f"fuzz_vm_{i}_{hf}", req, cs, rs, failures)
        elif kind == 1:
            # Random TRY/FINALLY/CATCH rethrow + compound mutation shapes
            turns = rng.randint(1, 5)
            sb = (
                ScriptBuilder()
                .op("TRY", bytes([10 + turns * 4, 0]))
                .op("TRY", bytes([0, 6]))
                .push_int(rng.choice([0, 1, 2])).op("PACK")
                .op("THROW")
                .op("ENDFINALLY")
            )
            sb = (
                ScriptBuilder()
                .op("TRY", bytes([8, 0]))
                .push_int(rng.randint(-10, 10)).op("THROW")
                .op("ENDTRY", bytes([4]))
                .op("DROP")
                .push_int(rng.randint(1, 100))
                .op("RET")
            )
            req = {"op": "exec_script", "hardfork": hf, "script_hex": sb.to_hex()}
            compare_case("fuzz", f"fuzz_try_{i}_{hf}", req, cs, rs, failures)
        elif kind == 2:
            # Random StdLib jsonDeserialize / atoi / strLen / serialize fuzz
            sub = (i // 5) % 4
            if sub == 0:
                nums = [0, -0.0, 1, -1, 1e17, 9223372036854775808.0, 1e-5, 1e20, rng.randint(-10**18, 10**18)]
                payload = json.dumps([rng.choice(nums), rng.choice(["abc", "\\n\t", "😀"]), rng.choice([True, False, None])])
                sb = ScriptBuilder().call_contract(std_le, "jsonDeserialize", CALL_ALL, [lambda s, p=payload: s.push_str(p)]).op("RET")
            elif sub == 1:
                txt = "".join(rng.choice(["0", "1", "9", "a", "F", "-", "+", " ", "\t", "_"]) for _ in range(rng.randint(1, 12)))
                base = rng.choice([10, 16, 8, 2])
                sb = ScriptBuilder().call_contract(std_le, "atoi", CALL_ALL, [lambda s, t=txt: s.push_str(t), lambda s, b=base: s.push_int(b)]).op("RET")
            elif sub == 2:
                txt = "".join(rng.choice(["a", "Z", "中", "😀", "\n", "\u200d", "1"]) for _ in range(rng.randint(0, 12)))
                sb = ScriptBuilder().call_contract(std_le, "strLen", CALL_ALL, [lambda s, t=txt: s.push_str(t)]).op("RET")
            else:
                v1 = rng.randint(-10**12, 10**12)
                s1 = rng.choice(["", "neo", "😀"])
                sb = (
                    ScriptBuilder()
                    .call_contract(std_le, "jsonSerialize", CALL_ALL, [lambda s, v=v1, t=s1: s.push_int(v).push_str(t).op("PUSH2").op("PACK")])
                    .op("RET")
                )
            req = {"op": "exec_script", "hardfork": hf, "script_hex": sb.to_hex()}
            compare_case("fuzz", f"fuzz_stdlib_{i}_{hf}", req, cs, rs, failures)
        elif kind == 3:
            # Random Manifest.extra JSON tree
            vals = ["0", "-0", "1", "9223372036854775807", "9223372036854775808", "100000000000000000", "0.00001", "1e20", "true", "null", '"x<y>"']
            extra_str = f'{{"k0":{rng.choice(vals)},"k1":[{rng.choice(vals)},{rng.choice(vals)}]}}'
            raw = (
                '{"name":"Fuzz","groups":[],"features":{},"supportedstandards":[],'
                '"abi":{"methods":[{"name":"m","parameters":[],"returntype":"Void","offset":0,"safe":true}],"events":[]},'
                f'"permissions":[],"trusts":"*","extra":{extra_str}}}'
            ).encode("utf-8")
            req = {"op": "parse_manifest", "manifest_hex": raw.hex()}
            compare_case("fuzz", f"fuzz_manifest_{i}", req, cs, rs, failures)
        elif kind == 4:
            # Random Signer / WitnessRule serialization & validation fuzz
            acct = bytes(rng.getrandbits(8) for _ in range(20))
            action = rng.choice([0x00, 0x01])
            cond = rng.choice([
                bytes([0x00, rng.choice([0, 1])]),
                bytes([0x20]),
                bytes([0x18]) + bytes(rng.getrandbits(8) for _ in range(20)),
                bytes([0x19]) + p256_pubkey_compressed(rng.randint(1, 1000)),
                bytes([0x19, 0x04]) + p256_pubkey_compressed(1)[1:] + (b"\x00" * 32),  # off-curve
            ])
            raw = acct + bytes([0x80, 0x01, action]) + cond
            req = {"op": "verify_signer", "signer_hex": raw.hex()}
            compare_case("fuzz", f"fuzz_signer_{i}", req, cs, rs, failures)
        elif kind == 5:
            parity_extended.fuzz_witness_condition_and_header(_extended_api(), rng, i, cs, rs, failures)
        elif kind == 6:
            parity_extended.fuzz_verify_tx(_extended_api(), rng, i, hashes, cs, rs, failures)
        elif kind == 7:
            parity_extended.fuzz_try_structured(_extended_api(), rng, i, cs, rs, failures)
        else:
            if (i // 9) % 4 == 0:
                parity_extended.fuzz_transfer_blocks(_extended_api(), rng, i, hashes, cs, rs, failures)
            else:
                parity_extended.fuzz_try_structured(_extended_api(), rng, i, cs, rs, failures)

    return fuzz_count


class _InjectingWorker:
    """Run the same cases on a different Rust storage backend."""

    def __init__(self, inner: Worker, extra: dict[str, Any]) -> None:
        self._inner = inner
        self._extra = extra

    def call(self, payload: dict[str, Any]) -> dict[str, Any]:
        return self._inner.call({**payload, **self._extra})


def add_oracle_options(parser: argparse.ArgumentParser) -> None:
    parser.add_argument("--rust-exe", type=Path, help="Rust oracle executable (overrides --release).")
    parser.add_argument("--csharp-dll", type=Path, help="C# oracle DLL to launch with dotnet.")


def oracle_sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        while chunk := stream.read(1024 * 1024):
            digest.update(chunk)
    return digest.hexdigest()


def select_oracles(
    args: argparse.Namespace, go_exe: Path | None = None,
) -> tuple[dict[str, Path], dict[str, str]]:
    """Hash the same files we pass to Worker, which launches from the repository root."""
    selected = {
        "cs": ("--csharp-dll", args.csharp_dll or CSHARP_DLL),
        "rs": ("--rust-exe", args.rust_exe or (RUST_EXE_RELEASE if args.release else RUST_EXE_DEBUG)),
    }
    if go_exe is not None:
        selected["go"] = ("--go-exe", go_exe)
    paths = {}
    hashes = {}
    errors = []
    for client, (option, file) in selected.items():
        path = file.absolute()
        try:
            if not path.is_file():
                errors.append(f"{option} requires an existing regular file: {path}")
                continue
            paths[client] = path
            hashes[client] = oracle_sha256(path)
        except OSError as exc:
            errors.append(f"Cannot read {option} {path}: {exc}")
    if errors:
        raise ValueError("\n".join(errors))
    return paths, hashes


def main() -> int:
    parser = argparse.ArgumentParser(description="Neo C# vs neo-rs differential parity suite")
    add_oracle_options(parser)
    parser.add_argument("--report", type=Path, default=REPORT_PATH, help="Output path for the JSON report.")
    parser.add_argument(
        "--suite",
        default="all",
        choices=[
            "all",
            "native-surface",
            "opcodes",
            "jit-verify",
            "syscalls",
            "natives",
            "manifest-codec",
            "block-persist",
            "system-blocks",
            "system-blocks-mdbx",
            "header-tx-attrs",
            "hardfork-matrix",
            "codec",
            "consensus-fsm",
            "rpc",
            "rpc-mdbx",
            "state-rpc",
            "state-rpc-mdbx",
            "plugins-rpc",
            "mempool",
            "negative-matrix",
            "contract-lifecycle",
            "governance",
            "oracle-crypto-stdlib",
            "oracle-filter",
            "deep-reentrancy-iterators",
            "deep-reentrancy-iterators-mdbx",
            "stm-conflict-fuzz",
            "v3116",
            "fuzz",
        ],
    )
    parser.add_argument("--fuzz-count", type=int, default=500)
    parser.add_argument("--seed", type=int, default=20261216)
    parser.add_argument(
        "--release",
        action="store_true",
        help="Use target/release/neo-parity-oracle instead of target/debug.",
    )
    args = parser.parse_args()
    if args.fuzz_count < 0 or (args.suite == "fuzz" and args.fuzz_count == 0):
        parser.error("a standalone fuzz run needs a positive count, and counts cannot be negative")

    try:
        paths, hashes_by_client = select_oracles(args)
    except ValueError as exc:
        print(exc, file=sys.stderr)
        return 2
    rust_exe = paths["rs"]
    other_exe = RUST_EXE_DEBUG if args.release else RUST_EXE_RELEASE
    if args.rust_exe is None and other_exe.exists() and other_exe.stat().st_mtime > rust_exe.stat().st_mtime:
        print(
            f"Warning: {other_exe} is newer than selected {rust_exe}; pass --release or rebuild debug.",
            file=sys.stderr,
        )

    failures: list[dict[str, Any]] = []
    summary: dict[str, tuple[int, int]] = {}
    t0 = time.time()
    coverage_reply: dict[str, Any] = {}

    with ExitStack() as workers:
        cs = workers.enter_context(closing(Worker(["dotnet", str(paths["cs"])], "csharp-oracle")))
        rs = workers.enter_context(closing(Worker([str(rust_exe)], "neo-parity-oracle")))
        # Always load native hashes from Huyao surface first.
        if args.suite in ("all", "native-surface"):
            total_ns, hashes = suite_native_surface(cs, rs, failures)
            fail_ns = sum(1 for f in failures if f["suite"] == "native-surface")
            summary["native-surface"] = (total_ns - fail_ns, fail_ns)
        else:
            ns_res = cs.call({"op": "native_surface", "hardfork": "huyao"})
            hashes = {c["name"]: uint160_from_hex_display(c["hash"]) for c in ns_res["contracts"]}
        _NATIVE_HASH_TO_NAME.clear()
        _NATIVE_HASH_TO_NAME.update({v: k for k, v in hashes.items()})

        if args.suite in ("all", "jit-verify"):
            before = len(failures)
            total = suite_jit_verify(cs, rs, hashes, failures)
            failed = len(failures) - before
            summary["jit-verify"] = (total - failed, failed)

        if args.suite in ("all", "opcodes"):
            before = len(failures)
            total = suite_opcodes(cs, rs, failures)
            failed = len(failures) - before
            summary["opcodes"] = (total - failed, failed)

        if args.suite in ("all", "syscalls"):
            before = len(failures)
            total = suite_syscalls(cs, rs, hashes, failures)
            failed = len(failures) - before
            summary["syscalls"] = (total - failed, failed)

        if args.suite in ("all", "natives"):
            before = len(failures)
            total = suite_natives(cs, rs, hashes, failures)
            failed = len(failures) - before
            summary["natives"] = (total - failed, failed)

        if args.suite in ("all", "hardfork-matrix"):
            before = len(failures)
            total = suite_hardfork_matrix(cs, rs, hashes, failures, seeds_checked=args.suite == "all")
            failed = len(failures) - before
            summary["hardfork-matrix"] = (total - failed, failed)

        if args.suite in ("all", "manifest-codec"):
            before = len(failures)
            total = suite_manifest_codec(cs, rs, failures)
            failed = len(failures) - before
            summary["manifest-codec"] = (total - failed, failed)

        if args.suite in ("all", "block-persist"):
            before = len(failures)
            total = suite_block_persist(cs, rs, hashes, failures)
            failed = len(failures) - before
            summary["block-persist"] = (total - failed, failed)

        if args.suite in ("all", "system-blocks"):
            before = len(failures)
            total = parity_extended.suite_system_blocks(_extended_api(), cs, rs, hashes, failures)
            failed = len(failures) - before
            summary["system-blocks"] = (total - failed, failed)

        if args.suite in ("all", "system-blocks-mdbx"):
            before = len(failures)
            rs_mdbx = _InjectingWorker(rs, {"storage_backend": "mdbx"})
            total = parity_extended.suite_system_blocks(_extended_api(), cs, rs_mdbx, hashes, failures)
            failed = len(failures) - before
            summary["system-blocks-mdbx"] = (total - failed, failed)

        if args.suite in ("all", "header-tx-attrs"):
            before = len(failures)
            total = parity_extended.suite_header_tx_attrs(_extended_api(), cs, rs, hashes, failures)
            failed = len(failures) - before
            summary["header-tx-attrs"] = (total - failed, failed)

        if args.suite in ("all", "codec"):
            before = len(failures)
            total = parity_codec.suite_codec(_EXTENDED_API_STATE | _extended_api(), cs, rs, hashes, failures, random.Random(args.seed), 40)
            _EXTENDED_API_STATE["codec_rust_stricter"] = parity_codec.LAST_STRICTER
            failed = len(failures) - before
            summary["codec"] = (total - failed, failed)

        if args.suite in ("all", "consensus-fsm"):
            before = len(failures)
            total = parity_consensus_fsm.suite_consensus_fsm(_extended_api(), cs, rs, hashes, failures)
            failed = len(failures) - before
            summary["consensus-fsm"] = (total - failed, failed)

        if args.suite in ("all", "rpc"):
            before = len(failures)
            total = parity_rpc.suite_rpc(_extended_api(), cs, rs, hashes, failures)
            failed = len(failures) - before
            summary["rpc"] = (total - failed, failed)

        if args.suite in ("all", "rpc-mdbx"):
            before = len(failures)
            rs_mdbx = _InjectingWorker(rs, {"storage_backend": "mdbx"})
            total = parity_rpc.suite_rpc(_extended_api(), cs, rs_mdbx, hashes, failures)
            failed = len(failures) - before
            summary["rpc-mdbx"] = (total - failed, failed)

        if args.suite in ("all", "state-rpc"):
            before = len(failures)
            total = parity_state.suite_state_rpc(_extended_api(), cs, rs, hashes, failures)
            failed = len(failures) - before
            summary["state-rpc"] = (total - failed, failed)

        if args.suite in ("all", "state-rpc-mdbx"):
            before = len(failures)
            rs_mdbx = _InjectingWorker(rs, {"storage_backend": "mdbx"})
            total = parity_state.suite_state_rpc(_extended_api(), cs, rs_mdbx, hashes, failures)
            failed = len(failures) - before
            summary["state-rpc-mdbx"] = (total - failed, failed)

        if args.suite in ("all", "plugins-rpc"):
            before = len(failures)
            total = parity_plugins_rpc.suite_plugins_rpc(_extended_api(), cs, rs, hashes, failures)
            failed = len(failures) - before
            summary["plugins-rpc"] = (total - failed, failed)

        if args.suite in ("all", "mempool"):
            before = len(failures)
            total = parity_mempool.suite_mempool(_extended_api(), cs, rs, hashes, failures, random.Random(args.seed))
            failed = len(failures) - before
            summary["mempool"] = (total - failed, failed)

        if args.suite in ("all", "negative-matrix"):
            before = len(failures)
            total = parity_negative.suite_negative_matrix(_extended_api(), cs, rs, hashes, failures)
            failed = len(failures) - before
            summary["negative-matrix"] = (total - failed, failed)

        if args.suite in ("all", "contract-lifecycle"):
            before = len(failures)
            total = parity_contracts.suite_contract_lifecycle(_extended_api(), cs, rs, hashes, failures)
            failed = len(failures) - before
            summary["contract-lifecycle"] = (total - failed, failed)

        if args.suite in ("all", "governance"):
            before = len(failures)
            total = parity_governance.suite_governance(_extended_api(), cs, rs, hashes, failures)
            failed = len(failures) - before
            summary["governance"] = (total - failed, failed)

        if args.suite in ("all", "oracle-crypto-stdlib"):
            before = len(failures)
            total = parity_oracle_crypto.suite_oracle_crypto_stdlib(_extended_api(), cs, rs, hashes, failures)
            failed = len(failures) - before
            summary["oracle-crypto-stdlib"] = (total - failed, failed)

        if args.suite in ("all", "oracle-filter"):
            before = len(failures)
            total = parity_oracle_filter.suite_oracle_filter(_extended_api(), cs, rs, failures)
            failed = len(failures) - before
            summary["oracle-filter"] = (total - failed, failed)

        if args.suite in ("all", "deep-reentrancy-iterators"):
            before = len(failures)
            total = parity_reentrancy.suite_deep_reentrancy_iterators(_extended_api(), cs, rs, hashes, failures)
            failed = len(failures) - before
            summary["deep-reentrancy-iterators"] = (total - failed, failed)

        if args.suite in ("all", "deep-reentrancy-iterators-mdbx"):
            before = len(failures)
            rs_mdbx = _InjectingWorker(rs, {"storage_backend": "mdbx"})
            total = parity_reentrancy.suite_deep_reentrancy_iterators(_extended_api(), cs, rs_mdbx, hashes, failures)
            failed = len(failures) - before
            summary["deep-reentrancy-iterators-mdbx"] = (total - failed, failed)

        if args.suite in ("all", "stm-conflict-fuzz"):
            before = len(failures)
            t_mem = parity_stm.suite_stm_conflict_fuzz(_extended_api(), cs, rs, hashes, failures, random.Random(args.seed), "memory")
            t_mdbx = parity_stm.suite_stm_conflict_fuzz(_extended_api(), cs, rs, hashes, failures, random.Random(args.seed), "mdbx")
            total = t_mem + t_mdbx
            failed = len(failures) - before
            summary["stm-conflict-fuzz"] = (total - failed, failed)

        if args.suite in ("all", "v3116"):
            before = len(failures)
            total = parity_v3116.suite_v3116(_extended_api(), cs, rs, hashes, failures)
            failed = len(failures) - before
            summary["v3116"] = (total - failed, failed)

        if args.suite in ("all", "fuzz"):
            before = len(failures)
            total = suite_fuzz(cs, rs, hashes, args.fuzz_count, args.seed, failures)
            failed = len(failures) - before
            summary["fuzz"] = (total - failed, failed)
        coverage_reply = cs.call({"op": "coverage", "reset": True}) if args.suite in ("all", "negative-matrix") else {}

    coverage_errors: list[str] = []
    coverage = {}
    fault_cov: dict[str, Any] = {}
    if args.suite == "all":
        coverage = parity_extended.dynamic_coverage_summary(coverage_reply)
        coverage_errors = parity_extended.verify_dynamic_coverage(coverage_reply)
    if args.suite in ("all", "negative-matrix") and coverage_reply:
        fault_cov = parity_extended.fault_coverage_summary(coverage_reply)

    elapsed = time.time() - t0
    report = {
        "elapsed_seconds": round(elapsed, 2),
        "oracle_sha256": hashes_by_client,
        "seed": args.seed,
        "fuzz_count": args.fuzz_count,
        "summary": {k: {"passed": v[0], "failed": v[1]} for k, v in summary.items()},
        "coverage_errors": coverage_errors,
        "coverage": coverage,
        "fault_coverage": fault_cov,
        "codec_rust_stricter": _EXTENDED_API_STATE.get("codec_rust_stricter", {}),
        "total_failures": len(failures),
        "failures": failures,
    }
    args.report.write_text(json.dumps(report, indent=2), encoding="utf-8")

    print("\n=== Neo C# v3.11.6 vs neo-rs Parity Summary ===")
    tot_p = 0
    tot_f = 0
    for suite_name, (p, f) in summary.items():
        tot_p += p
        tot_f += f
        print(f"  {suite_name:<16} passed={p:<5} failed={f}")
    print(f"  TOTAL            passed={tot_p:<5} failed={tot_f}  ({elapsed:.2f}s)")
    if coverage_errors:
        print("\nProtocol coverage gate FAILED:", file=sys.stderr)
        for err in coverage_errors:
            print(f"  - {err}", file=sys.stderr)
    elif args.suite == "all":
        counts = "  ".join(f"{k}={v['covered']}/{v['total']}" for k, v in coverage.items())
        print(f"  COVERAGE GATE    (C# dynamic, expected engine states) {counts}")
    if fault_cov:
        print(f"  FAULT COVERAGE   (C# dynamic, FAULTed engines) opcodes={fault_cov['opcodes']}  syscalls={fault_cov['syscalls']}  natives={fault_cov['natives']}")
        if fault_cov["missing_fault_syscalls"]:
            print(f"    missing fault syscalls: {', '.join(fault_cov['missing_fault_syscalls'])}")
        if fault_cov["missing_fault_natives"]:
            print(f"    missing fault natives ({len(fault_cov['missing_fault_natives'])}): {', '.join(fault_cov['missing_fault_natives'][:20])}")
    if _EXTENDED_API_STATE.get("codec_rust_stricter"):
        print("  CODEC rust-stricter (C# accepts, neo-rs rejects; never emitted/relayed by C#):", _EXTENDED_API_STATE["codec_rust_stricter"])
    if failures:
        print(f"\nFirst 5 divergences (full report in {args.report}):")
        for item in failures[:5]:
            print(f"  [{item['suite']}] {item['name']}: {item['diff']}")
    return 1 if (failures or coverage_errors) else 0


if __name__ == "__main__":
    raise SystemExit(main())
