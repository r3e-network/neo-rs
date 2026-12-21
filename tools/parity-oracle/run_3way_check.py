#!/usr/bin/env python3
"""
5-State 3-way differential triangulation & 3-layer lens runner:
  Neo C# v3.11.3 (csharp-oracle)  vs  neo-go v0.124.0 (go-oracle)  vs  neo-rs (neo-parity-oracle)

Classifies every mutually-supported request into 5 majority-triangulated buckets:
  - ALL_MATCH       (CS == RS == GO)
  - RS_OUTLIER      (CS == GO != RS)  -> high-confidence neo-rs bug (CI hard gate = 0)
  - GO_OUTLIER      (CS == RS != GO)  -> high-confidence neo-go bug/divergence
  - CS_OUTLIER      (RS == GO != CS)  -> suspected official C# bug / quirk (ALL retained)
  - THREE_WAY_SPLIT (CS != GO != RS)  -> 3-way protocol ambiguity zone

Separates version lag (e.g. hardfork "iara" unsupported by neo-go v0.124.0) via
the symmetric `capabilities` handshake on all three oracles.

Applies 3 observation lenses:
  - L1 Hard Consensus Lens (VMState, exact gas, storage diff, StateRoot, notifications, fees)
  - L2 Caught Exception Bytes Lens (TRY/CATCH on-chain ByteString divergence)
  - L3 Cross-Client Wire Partition Lens (accept/relay vs reject/disconnect splits)
Plus 6-way cross-client Merkle proof互验 (`getproof` -> `verifyproof` across CS/GO/RS)
and root-cause fingerprint auto-clustering.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import random
import re
import sys
import time
from collections import defaultdict
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import run_parity_suite as rps  # noqa: E402
import parity_codec  # noqa: E402
import parity_consensus_fsm  # noqa: E402
import parity_contracts  # noqa: E402
import parity_extended  # noqa: E402
import parity_governance  # noqa: E402
import parity_mempool  # noqa: E402
import parity_negative  # noqa: E402
import parity_oracle_crypto  # noqa: E402
import parity_oracle_filter  # noqa: E402
import parity_plugins_rpc  # noqa: E402
import parity_reentrancy  # noqa: E402
import parity_rpc  # noqa: E402
import parity_state  # noqa: E402
import parity_stm  # noqa: E402

GO_EXE = HERE / "go-oracle" / ("go-oracle.exe" if os.name == "nt" else "go-oracle")
REPORT_3WAY = HERE / "last_3way_report.json"

ALL_18_OPS = {
    "capabilities",
    "native_surface",
    "exec_script",
    "exec_block",
    "exec_blocks",
    "parse_manifest",
    "verify_signer",
    "verify_tx",
    "verify_header",
    "p2p_decode",
    "dbft_decode",
    "consensus_fsm",
    "mempool_sim",
    "oracle_filter",
    "oracle_policy",
    "rpc_batch",
    "state_rpc_batch",
    "plugins_rpc_batch",
}

WIRE_ACCEPT_OPS = {
    "p2p_decode": "ok",
    "dbft_decode": "verify",
    "verify_signer": "ok",
    "verify_tx": "deserialize_ok",
    "verify_header": "verify_ok",
}

INDEX_RE = re.compile(r"\[\d+\]")
OPCODE_BY_BYTE = {byte: name for name, byte, _, _ in parity_extended.NEO_VM_OPCODES_V3113}


CONSENSUS_PROTO_KEYS = {
    "network",
    "validatorscount",
    "msperblock",
    "maxvaliduntilblockincrement",
    "maxtraceableblocks",
    "addressversion",
    "maxtransactionsperblock",
    "memorypoolmaxtransactions",
    "initialgasdistribution",
}


def _read_var_int(buf: bytes, pos: int, max_val: int) -> tuple[int, int] | None:
    if pos >= len(buf):
        return None
    fb = buf[pos]
    pos += 1
    if fb == 0xFD:
        if pos + 2 > len(buf):
            return None
        v = int.from_bytes(buf[pos:pos + 2], "little")
        pos += 2
    elif fb == 0xFE:
        if pos + 4 > len(buf):
            return None
        v = int.from_bytes(buf[pos:pos + 4], "little")
        pos += 4
    elif fb == 0xFF:
        if pos + 8 > len(buf):
            return None
        v = int.from_bytes(buf[pos:pos + 8], "little")
        pos += 8
    else:
        v = fb
    if v > max_val:
        return None
    return v, pos


def _write_var_int(v: int) -> bytes:
    if v < 0xFD:
        return bytes([v])
    if v <= 0xFFFF:
        return b"\xfd" + v.to_bytes(2, "little")
    if v <= 0xFFFFFFFF:
        return b"\xfe" + v.to_bytes(4, "little")
    return b"\xff" + v.to_bytes(8, "little")


def canonicalize_mpt_proof_b64(b64: str) -> str | None:
    try:
        raw = base64.b64decode(b64, validate=True)
    except Exception:
        return None
    kv = _read_var_int(raw, 0, 1024)
    if kv is None:
        return None
    klen, pos = kv
    if pos + klen > len(raw):
        return None
    key = raw[pos:pos + klen]
    pos += klen
    cv = _read_var_int(raw, pos, 1024)
    if cv is None:
        return None
    cnt, pos = cv
    nodes: list[bytes] = []
    for _ in range(cnt):
        nv = _read_var_int(raw, pos, 65535)
        if nv is None:
            return None
        nlen, pos = nv
        if pos + nlen > len(raw):
            return None
        nodes.append(raw[pos:pos + nlen])
        pos += nlen
    if pos != len(raw):
        return None
    nodes.sort()
    out = bytearray(_write_var_int(len(key)))
    out.extend(key)
    out.extend(_write_var_int(len(nodes)))
    for n in nodes:
        out.extend(_write_var_int(len(n)))
        out.extend(n)
    return base64.b64encode(bytes(out)).decode("ascii")


def _mask_interop_ids(val: Any) -> Any:
    if isinstance(val, dict):
        dc = dict(val)
        if dc.get("type") == "InteropInterface" and isinstance(dc.get("id"), str):
            dc["id"] = "<UUID>"
        if "value" in dc:
            dc["value"] = _mask_interop_ids(dc["value"])
        return dc
    if isinstance(val, list):
        return [_mask_interop_ids(item) for item in val]
    return val


def normalize_l1(op: str, resp: dict[str, Any], req: dict[str, Any] | None = None) -> dict[str, Any]:
    """L1 hard-consensus normalization: strip human-readable error strings & harness-only fields."""
    out = dict(resp)
    if "fault" in out and out["fault"] is not None:
        out["fault"] = "<FAULT>"
    if "error" in out and isinstance(out["error"], str):
        out["error"] = "<ERR>"
    if "tx_results" in out and isinstance(out["tx_results"], list):
        norm_txs = []
        for t in out["tx_results"]:
            tc = dict(t)
            if "fault" in tc and tc["fault"] is not None:
                tc["fault"] = "<FAULT>"
            norm_txs.append(tc)
        out["tx_results"] = norm_txs
    if "per_block" in out and isinstance(out["per_block"], list):
        strip_tx = req is not None and req.get("mode") in ("noreceipt", "verify", "canonical", "batch")
        strip_rpc_zero_sr = op == "rpc_batch"
        norm_blocks = []
        for b in out["per_block"]:
            bc = dict(b)
            if strip_rpc_zero_sr:
                bc.pop("state_root", None)
            if strip_tx:
                bc.pop("tx_results", None)
            elif "tx_results" in bc and isinstance(bc["tx_results"], list):
                if len(bc["tx_results"]) == 0:
                    bc.pop("tx_results", None)
                else:
                    norm_txs = []
                    for t in bc["tx_results"]:
                        tc = dict(t)
                        if "fault" in tc and tc["fault"] is not None:
                            tc["fault"] = "<FAULT>"
                        norm_txs.append(tc)
                    bc["tx_results"] = norm_txs
            norm_blocks.append(bc)
        out["per_block"] = norm_blocks
    if op == "parse_manifest" and not out.get("ok"):
        out = {"ok": False}
    if op in ("rpc_batch", "state_rpc_batch", "plugins_rpc_batch"):
        # Normalize RPC error message text while preserving error code & result payloads.
        resps = out.get("responses")
        calls = (req or {}).get("calls") if isinstance(req, dict) else None
        if isinstance(resps, list):
            norm_resps = []
            for call_idx, r in enumerate(resps):
                if not isinstance(r, dict):
                    norm_resps.append(r)
                    continue
                method = (
                    calls[call_idx].get("method")
                    if isinstance(calls, list) and call_idx < len(calls) and isinstance(calls[call_idx], dict)
                    else None
                )
                rc = dict(r)
                if isinstance(rc.get("error"), dict):
                    ec = dict(rc["error"])
                    if "message" in ec:
                        ec["message"] = "<RPC_ERR>"
                    ec.pop("data", None)
                    rc["error"] = ec
                if op == "state_rpc_batch" and method == "getproof" and isinstance(rc.get("result"), str):
                    canon = canonicalize_mpt_proof_b64(rc["result"])
                    if canon is not None:
                        rc["result"] = canon
                if isinstance(rc.get("result"), dict):
                    res_obj = dict(rc["result"])
                    if op in ("rpc_batch", "state_rpc_batch") and "localrootindex" in res_obj and res_obj.get("validatedrootindex") in (None, 0):
                        res_obj["validatedrootindex"] = None
                    if op == "state_rpc_batch" and method == "findstates":
                        for pk in ("firstProof", "lastProof"):
                            if isinstance(res_obj.get(pk), str):
                                canon = canonicalize_mpt_proof_b64(res_obj[pk])
                                if canon is not None:
                                    res_obj[pk] = canon
                    if isinstance(res_obj.get("session"), str) and res_obj["session"]:
                        res_obj["session"] = "<UUID>"
                    if "stack" in res_obj:
                        res_obj["stack"] = _mask_interop_ids(res_obj["stack"])
                    if "useragent" in res_obj and isinstance(res_obj.get("protocol"), dict):
                        for tk in ("useragent", "nonce", "tcpport", "wsport", "rpc"):
                            res_obj.pop(tk, None)
                        res_obj["protocol"] = {
                            k: v for k, v in res_obj["protocol"].items() if k in CONSENSUS_PROTO_KEYS
                        }
                    rc["result"] = res_obj
                norm_resps.append(rc)
            out["responses"] = norm_resps
    if op in ("exec_blocks", "exec_block"):
        storage_field = "final_storage" if op == "exec_blocks" else "storage"
        if isinstance(out.get(storage_field), list):
            out[storage_field] = [e for e in out[storage_field] if not (isinstance(e, dict) and e.get("id") == -4)]
    if op == "consensus_fsm" and isinstance(out.get("steps"), list):
        # Preserve per-step emitted types, view/primary/height/commit progression.
        out["steps"] = list(out["steps"])
    return out


def first_script_opcode_hint(req: dict[str, Any]) -> str:
    op = req.get("op", "")
    if op in ("rpc_batch", "state_rpc_batch", "plugins_rpc_batch"):
        calls = req.get("calls") or []
        if calls and isinstance(calls[0], dict):
            return str(calls[0].get("method", ""))
    if op == "oracle_policy":
        return str(req.get("kind", ""))
    if op == "oracle_filter":
        return str(req.get("filter") or "<raw>")[:40]
    if op in ("mempool_sim", "consensus_fsm"):
        steps = req.get("steps") or []
        actions = [str(s.get("action", "")) for s in steps if isinstance(s, dict)]
        return ",".join(dict.fromkeys(actions))[:48]
    s_hex = req.get("script_hex", "")
    if s_hex:
        try:
            raw = bytes.fromhex(s_hex)
            if raw:
                names = []
                i = 0
                while i < len(raw) and len(names) < 4:
                    b = raw[i]
                    name = OPCODE_BY_BYTE.get(b, f"0x{b:02x}")
                    if name not in ("NOP", "PUSH0", "PUSH1"):
                        names.append(name)
                    i += 1
                if names:
                    return ">".join(names)
                return OPCODE_BY_BYTE.get(raw[0], f"0x{raw[0]:02x}")
        except ValueError:
            pass
    return op


def diff_path_signature(diff_str: str | None) -> str:
    if not diff_str:
        return "none"
    head = diff_str.split(":", 1)[0].strip()
    return INDEX_RE.sub("[*]", head)[:80]


def detect_l2_exception_bytes(
    req: dict[str, Any],
    r_cs: dict[str, Any],
    r_go: dict[str, Any],
    r_rs: dict[str, Any],
) -> dict[str, Any] | None:
    """L2: detect caught TRY/CATCH exception ByteString differences even if gas/state match."""
    op = req.get("op", "")
    if op != "exec_script":
        return None
    s_hex = req.get("script_hex", "").lower()
    if "3b" not in s_hex and "3c" not in s_hex:  # TRY / TRY_L
        return None
    if not (r_cs.get("vm_state") == r_go.get("vm_state") == r_rs.get("vm_state") == "HALT"):
        return None
    st_cs = r_cs.get("result_stack") or []
    st_go = r_go.get("result_stack") or []
    st_rs = r_rs.get("result_stack") or []
    if st_cs == st_go == st_rs:
        return None
    def has_bs(st: list[Any]) -> bool:
        return any(isinstance(x, dict) and x.get("t") in ("ByteString", "Buffer") for x in st)
    if has_bs(st_cs) or has_bs(st_go) or has_bs(st_rs):
        def fmt(st: list[Any]) -> list[Any]:
            out = []
            for x in st:
                if isinstance(x, dict) and x.get("t") in ("ByteString", "Buffer"):
                    raw_hex = x.get("v", "")
                    try:
                        txt = bytes.fromhex(raw_hex).decode("utf-8", errors="replace")
                    except ValueError:
                        txt = raw_hex
                    out.append({"t": x["t"], "utf8": txt[:160], "hex": raw_hex[:160]})
                else:
                    out.append(x)
            return out
        return {
            "cs": fmt(st_cs),
            "go": fmt(st_go),
            "rs": fmt(st_rs),
            "cs_eq_rs": st_cs == st_rs,
            "cs_eq_go": st_cs == st_go,
            "rs_eq_go": st_rs == st_go,
        }
    return None


def detect_l3_wire_partition(
    op: str,
    r_cs: dict[str, Any],
    r_go: dict[str, Any],
    r_rs: dict[str, Any],
) -> dict[str, Any] | None:
    """L3: detect accept/relay vs reject/disconnect cross-client wire partitions."""
    field = WIRE_ACCEPT_OPS.get(op)
    if not field:
        return None
    vals = {
        "cs": bool(r_cs.get(field, False)),
        "go": bool(r_go.get(field, False)),
        "rs": bool(r_rs.get(field, False)),
    }
    if op == "dbft_decode":
        vals["cs"] = bool(r_cs.get("ok", False)) and bool(r_cs.get("verify", False))
        vals["go"] = bool(r_go.get("ok", False)) and bool(r_go.get("verify", False))
        vals["rs"] = bool(r_rs.get("ok", False)) and bool(r_rs.get("verify", False))
    elif op == "verify_header":
        vals["cs"] = bool(r_cs.get("deserialize_ok", False)) and bool(r_cs.get("verify_ok", False))
        vals["go"] = bool(r_go.get("deserialize_ok", False)) and bool(r_go.get("verify_ok", False))
        vals["rs"] = bool(r_rs.get("deserialize_ok", False)) and bool(r_rs.get("verify_ok", False))
    elif op == "verify_tx":
        vals["cs"] = bool(r_cs.get("deserialize_ok", False)) and r_cs.get("state_dependent") == "Succeed"
        vals["go"] = bool(r_go.get("deserialize_ok", False)) and r_go.get("state_dependent") == "Succeed"
        vals["rs"] = bool(r_rs.get("deserialize_ok", False)) and r_rs.get("state_dependent") == "Succeed"
    if len(set(vals.values())) > 1:
        return {
            "op": op,
            "accepts": [k for k, v in vals.items() if v],
            "rejects": [k for k, v in vals.items() if not v],
        }
    return None


def cross_verify_merkle_proofs(
    cs: rps.Worker,
    go: rps.Worker,
    rs: rps.Worker,
    req: dict[str, Any],
    r_cs: dict[str, Any],
    r_go: dict[str, Any],
    r_rs: dict[str, Any],
) -> list[dict[str, Any]]:
    """6-way cross-client proof verification (cs->go, cs->rs, go->cs, go->rs, rs->cs, rs->go)."""
    calls = req.get("calls") or []
    issues: list[dict[str, Any]] = []
    workers = {"cs": cs, "go": go, "rs": rs}
    resps = {"cs": r_cs, "go": r_go, "rs": r_rs}

    for call_idx, call in enumerate(calls):
        if not isinstance(call, dict):
            continue
        method = call.get("method")
        if method not in ("getproof", "findstates"):
            continue
        params = call.get("params") or []
        if not params:
            continue
        root_hash = params[0]
        if isinstance(root_hash, str) and root_hash.startswith("$ROOT:"):
            try:
                h_idx = int(root_hash[6:])
                pb = r_cs.get("per_block") or []
                raw_hex = pb[h_idx].get("state_root") if h_idx < len(pb) else None
                if isinstance(raw_hex, str) and raw_hex:
                    root_hash = "0x" + bytes.fromhex(raw_hex)[::-1].hex()
            except Exception:
                pass
        proofs: dict[str, list[str]] = {}
        for name, r in resps.items():
            lst = r.get("responses")
            if isinstance(lst, list) and call_idx < len(lst) and isinstance(lst[call_idx], dict):
                if method == "getproof":
                    val = lst[call_idx].get("result")
                    if isinstance(val, str) and val:
                        proofs[name] = [val]
                else:
                    robj = lst[call_idx].get("result")
                    if isinstance(robj, dict):
                        found = [robj[k] for k in ("firstProof", "lastProof") if isinstance(robj.get(k), str) and robj[k]]
                        if found:
                            proofs[name] = found
        if not proofs:
            continue
        for producer, proof_list in proofs.items():
            for proof_b64 in proof_list:
                for verifier, worker in workers.items():
                    if producer == verifier:
                        continue
                    vreq = {
                        "op": "state_rpc_batch",
                        "hardfork": req.get("hardfork", "huyao"),
                        "blocks": req.get("blocks", []),
                        "calls": [{"method": "verifyproof", "params": [root_hash, proof_b64]}],
                    }
                    if "hardfork_schedule" in req:
                        vreq["hardfork_schedule"] = req["hardfork_schedule"]
                    vresp = worker.call(vreq)
                    vlist = vresp.get("responses") if isinstance(vresp, dict) else None
                    ok = (
                        isinstance(vlist, list)
                        and len(vlist) == 1
                        and isinstance(vlist[0], dict)
                        and vlist[0].get("result") is not None
                        and vlist[0].get("error") is None
                    )
                    if not ok:
                        issues.append({
                            "direction": f"{producer}->{verifier}",
                            "method": method,
                            "root_hash": root_hash,
                            "verifier_response": vresp,
                        })
    return issues


def classify_5state(
    n_cs: dict[str, Any],
    n_go: dict[str, Any],
    n_rs: dict[str, Any],
) -> tuple[str, dict[str, str | None]]:
    d_cs_rs = rps.first_diff(n_cs, n_rs)
    d_cs_go = rps.first_diff(n_cs, n_go)
    d_rs_go = rps.first_diff(n_rs, n_go)
    eq_cs_rs = d_cs_rs is None
    eq_cs_go = d_cs_go is None
    eq_rs_go = d_rs_go is None
    diffs = {"cs_vs_rs": d_cs_rs, "cs_vs_go": d_cs_go, "rs_vs_go": d_rs_go}
    if eq_cs_rs and eq_cs_go:
        return "ALL_MATCH", diffs
    if eq_cs_go and not eq_cs_rs:
        return "RS_OUTLIER", diffs
    if eq_cs_rs and not eq_cs_go:
        return "GO_OUTLIER", diffs
    if eq_rs_go and not eq_cs_rs:
        return "CS_OUTLIER", diffs
    return "THREE_WAY_SPLIT", diffs


def record_cluster(
    clusters: dict[str, dict[str, Any]],
    bucket: str,
    suite: str,
    name: str,
    req: dict[str, Any],
    diffs: dict[str, str | None],
    r_cs: dict[str, Any],
    r_go: dict[str, Any],
    r_rs: dict[str, Any],
) -> None:
    op = req.get("op", "")
    hint = first_script_opcode_hint(req)
    sig = diff_path_signature(diffs.get("cs_vs_go") or diffs.get("cs_vs_rs") or diffs.get("rs_vs_go"))
    fp_raw = f"{op}|{bucket}|{hint}|{sig}"
    fp = hashlib.sha1(fp_raw.encode("utf-8")).hexdigest()[:12]
    entry = clusters.get(fp)
    if entry is None:
        entry = {
            "fingerprint": fp,
            "key": fp_raw,
            "op": op,
            "classification": bucket,
            "hint": hint,
            "diff_path": sig,
            "count": 0,
            "samples": [],
        }
        clusters[fp] = entry
    entry["count"] += 1
    if len(entry["samples"]) < 3:
        entry["samples"].append({
            "suite": suite,
            "name": name,
            "hardfork": req.get("hardfork", "huyao"),
            "diffs": {k: v for k, v in diffs.items() if v is not None},
            "req": req,
            "responses": {"cs": r_cs, "go": r_go, "rs": r_rs},
        })


def main() -> int:
    parser = argparse.ArgumentParser(
        description="5-state 3-way triangulation: C# v3.11.3 vs neo-go v0.124.0 vs neo-rs"
    )
    parser.add_argument("--fuzz-count", type=int, default=5000)
    parser.add_argument("--seed", type=int, default=20261220)
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--suite", default="all", help="all or comma-separated suite names")
    parser.add_argument("--skip-proof-xcheck", action="store_true")
    parser.add_argument("--report", default=str(REPORT_3WAY))
    args = parser.parse_args()

    rust_exe = rps.RUST_EXE_RELEASE if args.release else rps.RUST_EXE_DEBUG
    for label, path in [("C# oracle", rps.CSHARP_DLL), ("Go oracle", GO_EXE), ("Rust oracle", rust_exe)]:
        if not path.exists():
            print(f"Missing {label}: {path}", file=sys.stderr)
            return 2

    cs = rps.Worker(["dotnet", str(rps.CSHARP_DLL)], "csharp-oracle")
    go = rps.Worker([str(GO_EXE)], "go-oracle")
    rs = rps.Worker([str(rust_exe)], "neo-parity-oracle")

    counts = {
        "total": 0,
        "version_lag": 0,
        "ALL_MATCH": 0,
        "RS_OUTLIER": 0,
        "GO_OUTLIER": 0,
        "CS_OUTLIER": 0,
        "THREE_WAY_SPLIT": 0,
        "harness_error": 0,
        "l2_exception_bytes": 0,
        "l3_wire_partitions": 0,
        "proof_xcheck_issues": 0,
    }
    clusters: dict[str, dict[str, Any]] = {}
    rs_outliers_all: list[dict[str, Any]] = []
    cs_outliers_all: list[dict[str, Any]] = []
    l2_findings: list[dict[str, Any]] = []
    l3_findings: list[dict[str, Any]] = []
    harness_errors: list[dict[str, Any]] = []
    proof_issues: list[dict[str, Any]] = []
    per_suite_counts: dict[str, dict[str, int]] = defaultdict(lambda: defaultdict(int))
    t0 = time.time()

    try:
        # 0. Symmetric capabilities handshake
        cap_cs = cs.call({"op": "capabilities"})
        cap_go = go.call({"op": "capabilities"})
        cap_rs = rs.call({"op": "capabilities"})
        caps = {"cs": cap_cs, "go": cap_go, "rs": cap_rs}
        common_hfs = (
            set(cap_cs.get("hardforks", []))
            & set(cap_go.get("hardforks", []))
            & set(cap_rs.get("hardforks", []))
        )
        print(
            f"Capabilities: cs={cap_cs.get('version')} go={cap_go.get('version')} "
            f"rs={cap_rs.get('version')} common_hardforks={len(common_hfs)}"
        )

        # Capture every op executed across all deterministic + fuzz suites in run_parity_suite.py
        captured: list[tuple[str, dict[str, Any], dict[str, Any]]] = []
        current_suite = ["init"]

        class CaptureWorker:
            def __init__(self, inner: rps.Worker, record: bool) -> None:
                self.inner = inner
                self.record = record

            def call(self, payload: dict[str, Any]) -> dict[str, Any]:
                res = self.inner.call(payload)
                if self.record and payload.get("op") in ALL_18_OPS:
                    captured.append((current_suite[0], payload, res))
                return res

        cap_w_cs = CaptureWorker(cs, True)
        cap_w_rs = CaptureWorker(rs, False)
        dummy_fails: list[dict[str, Any]] = []

        ns = cs.call({"op": "native_surface", "hardfork": "huyao"})
        hashes = {c["name"]: rps.uint160_from_hex_display(c["hash"]) for c in ns["contracts"]}
        rps._NATIVE_HASH_TO_NAME.clear()
        rps._NATIVE_HASH_TO_NAME.update({v: k for k, v in hashes.items()})
        api = rps._extended_api()

        selected = set(args.suite.split(",")) if args.suite != "all" else {
            "native-surface", "opcodes", "syscalls", "natives", "hardfork-matrix",
            "manifest-codec", "block-persist", "system-blocks", "header-tx-attrs",
            "codec", "consensus-fsm", "rpc", "state-rpc", "plugins-rpc", "mempool",
            "negative-matrix", "contract-lifecycle", "governance",
            "oracle-crypto-stdlib", "oracle-filter", "deep-reentrancy-iterators",
            "stm-conflict-fuzz", "fuzz",
        }

        def run_suite(tag: str, fn) -> None:
            if tag not in selected:
                return
            current_suite[0] = tag
            fn()

        run_suite("native-surface", lambda: rps.suite_native_surface(cap_w_cs, cap_w_rs, dummy_fails))
        run_suite("opcodes", lambda: rps.suite_opcodes(cap_w_cs, cap_w_rs, dummy_fails))
        run_suite("syscalls", lambda: rps.suite_syscalls(cap_w_cs, cap_w_rs, hashes, dummy_fails))
        run_suite("natives", lambda: rps.suite_natives(cap_w_cs, cap_w_rs, hashes, dummy_fails))
        run_suite("hardfork-matrix", lambda: rps.suite_hardfork_matrix(cap_w_cs, cap_w_rs, hashes, dummy_fails))
        run_suite("manifest-codec", lambda: rps.suite_manifest_codec(cap_w_cs, cap_w_rs, dummy_fails))
        run_suite("block-persist", lambda: rps.suite_block_persist(cap_w_cs, cap_w_rs, hashes, dummy_fails))
        run_suite("system-blocks", lambda: parity_extended.suite_system_blocks(api, cap_w_cs, cap_w_rs, hashes, dummy_fails))
        run_suite("header-tx-attrs", lambda: parity_extended.suite_header_tx_attrs(api, cap_w_cs, cap_w_rs, hashes, dummy_fails))
        run_suite("codec", lambda: parity_codec.suite_codec(rps._EXTENDED_API_STATE | api, cap_w_cs, cap_w_rs, hashes, dummy_fails, random.Random(args.seed), 40))
        run_suite("consensus-fsm", lambda: parity_consensus_fsm.suite_consensus_fsm(api, cap_w_cs, cap_w_rs, hashes, dummy_fails))
        run_suite("rpc", lambda: parity_rpc.suite_rpc(api, cap_w_cs, cap_w_rs, hashes, dummy_fails))
        run_suite("state-rpc", lambda: parity_state.suite_state_rpc(api, cap_w_cs, cap_w_rs, hashes, dummy_fails))
        run_suite("plugins-rpc", lambda: parity_plugins_rpc.suite_plugins_rpc(api, cap_w_cs, cap_w_rs, hashes, dummy_fails))
        run_suite("mempool", lambda: parity_mempool.suite_mempool(api, cap_w_cs, cap_w_rs, hashes, dummy_fails, random.Random(args.seed)))
        run_suite("negative-matrix", lambda: parity_negative.suite_negative_matrix(api, cap_w_cs, cap_w_rs, hashes, dummy_fails))
        run_suite("contract-lifecycle", lambda: parity_contracts.suite_contract_lifecycle(api, cap_w_cs, cap_w_rs, hashes, dummy_fails))
        run_suite("governance", lambda: parity_governance.suite_governance(api, cap_w_cs, cap_w_rs, hashes, dummy_fails))
        run_suite("oracle-crypto-stdlib", lambda: parity_oracle_crypto.suite_oracle_crypto_stdlib(api, cap_w_cs, cap_w_rs, hashes, dummy_fails))
        run_suite("oracle-filter", lambda: parity_oracle_filter.suite_oracle_filter(api, cap_w_cs, cap_w_rs, dummy_fails))
        run_suite("deep-reentrancy-iterators", lambda: parity_reentrancy.suite_deep_reentrancy_iterators(api, cap_w_cs, cap_w_rs, hashes, dummy_fails))
        run_suite("stm-conflict-fuzz", lambda: parity_stm.suite_stm_conflict_fuzz(api, cap_w_cs, cap_w_rs, hashes, dummy_fails, random.Random(args.seed), "memory"))
        run_suite("fuzz", lambda: rps.suite_fuzz(cap_w_cs, cap_w_rs, hashes, args.fuzz_count, args.seed, dummy_fails))

        print(f"Captured {len(captured)} requests across {len(selected)} suites; running 5-state triangulation...")

        for idx, (suite, req, r_cs) in enumerate(captured):
            op = req.get("op", "")
            hf = req.get("hardfork", "huyao")
            counts["total"] += 1
            if hf not in common_hfs and op not in ("capabilities", "parse_manifest", "verify_signer", "p2p_decode", "dbft_decode", "oracle_filter", "oracle_policy"):
                counts["version_lag"] += 1
                per_suite_counts[suite]["version_lag"] += 1
                continue

            r_go = go.call(req)
            r_rs = rs.call(req)

            if any("harness_error" in r for r in (r_cs, r_go, r_rs) if isinstance(r, dict)):
                counts["harness_error"] += 1
                per_suite_counts[suite]["harness_error"] += 1
                if len(harness_errors) < 50:
                    harness_errors.append({
                        "suite": suite,
                        "name": f"case_{idx}",
                        "op": op,
                        "cs_err": r_cs.get("harness_error"),
                        "go_err": r_go.get("harness_error"),
                        "rs_err": r_rs.get("harness_error"),
                    })
                continue

            # L2 check (raw caught exception ByteStrings before any normalization)
            l2 = detect_l2_exception_bytes(req, r_cs, r_go, r_rs)
            if l2 is not None:
                counts["l2_exception_bytes"] += 1
                if len(l2_findings) < 100:
                    l2_findings.append({"suite": suite, "name": f"case_{idx}", "script_hex": req.get("script_hex", "")[:240], **l2})

            # L3 check (wire accept/reject partition)
            l3 = detect_l3_wire_partition(op, r_cs, r_go, r_rs)
            if l3 is not None:
                counts["l3_wire_partitions"] += 1
                if len(l3_findings) < 100:
                    l3_findings.append({"suite": suite, "name": f"case_{idx}", **l3})

            # 6-way Merkle proof cross-verification on state_rpc_batch
            if not args.skip_proof_xcheck and op == "state_rpc_batch":
                pi = cross_verify_merkle_proofs(cs, go, rs, req, r_cs, r_go, r_rs)
                if pi:
                    counts["proof_xcheck_issues"] += len(pi)
                    proof_issues.extend(pi[:20])

            # L1 5-state majority triangulation (with CS vs RS LedgerContract -4 guard)
            n_cs = normalize_l1(op, r_cs, req)
            n_go = normalize_l1(op, r_go, req)
            n_rs = normalize_l1(op, r_rs, req)
            bucket, diffs = classify_5state(n_cs, n_go, n_rs)
            if op in ("exec_blocks", "exec_block") and bucket in ("ALL_MATCH", "GO_OUTLIER"):
                sf = "final_storage" if op == "exec_blocks" else "storage"
                cs_l = [e for e in (r_cs.get(sf) or []) if isinstance(e, dict) and e.get("id") == -4]
                rs_l = [e for e in (r_rs.get(sf) or []) if isinstance(e, dict) and e.get("id") == -4]
                if cs_l != rs_l:
                    bucket = "RS_OUTLIER"
                    diffs["cs_vs_rs"] = f"{sf}.ledger(-4): len cs={len(cs_l)} rs={len(rs_l)}"
            counts[bucket] += 1
            per_suite_counts[suite][bucket] += 1

            if bucket != "ALL_MATCH":
                record_cluster(clusters, bucket, suite, f"case_{idx}", req, diffs, r_cs, r_go, r_rs)
                if bucket == "RS_OUTLIER":
                    rs_outliers_all.append({"suite": suite, "name": f"case_{idx}", "op": op, "diffs": diffs, "req": req})
                elif bucket == "CS_OUTLIER":
                    cs_outliers_all.append({"suite": suite, "name": f"case_{idx}", "op": op, "diffs": diffs, "req": req})

            if (idx + 1) % 3000 == 0:
                print(
                    f"  progress {idx+1}/{len(captured)}: match={counts['ALL_MATCH']} "
                    f"RS={counts['RS_OUTLIER']} GO={counts['GO_OUTLIER']} "
                    f"CS={counts['CS_OUTLIER']} SPLIT={counts['THREE_WAY_SPLIT']} "
                    f"lag={counts['version_lag']} herr={counts['harness_error']}"
                )
    finally:
        cs.close()
        go.close()
        rs.close()

    elapsed = round(time.time() - t0, 2)
    sorted_clusters = sorted(clusters.values(), key=lambda c: (c["classification"] != "RS_OUTLIER", -c["count"]))
    report = {
        "elapsed_seconds": elapsed,
        "seed": args.seed,
        "fuzz_count": args.fuzz_count,
        "capabilities": caps,
        "counts": counts,
        "per_suite": {k: dict(v) for k, v in sorted(per_suite_counts.items())},
        "cluster_count": len(sorted_clusters),
        "clusters": sorted_clusters,
        "rs_outliers": rs_outliers_all,
        "cs_outliers": cs_outliers_all,  # ALL retained, never truncated
        "caught_exception_bytes_divergence": l2_findings,
        "wire_partition_vectors": l3_findings,
        "proof_xcheck_issues": proof_issues,
        "harness_errors": harness_errors,
    }
    Path(args.report).write_text(json.dumps(report, indent=2), encoding="utf-8")

    print("\n=== 5-State 3-Way Triangulation Summary ===")
    print(f"  total={counts['total']}  elapsed={elapsed:.2f}s  version_lag={counts['version_lag']}  harness_error={counts['harness_error']}")
    print(f"  ALL_MATCH       = {counts['ALL_MATCH']}")
    print(f"  RS_OUTLIER      = {counts['RS_OUTLIER']}  (CI hard gate = 0)")
    print(f"  GO_OUTLIER      = {counts['GO_OUTLIER']}")
    print(f"  CS_OUTLIER      = {counts['CS_OUTLIER']}  (ALL retained)")
    print(f"  THREE_WAY_SPLIT = {counts['THREE_WAY_SPLIT']}")
    print(f"  L2 caught_exception_bytes = {counts['l2_exception_bytes']}")
    print(f"  L3 wire_partition_vectors = {counts['l3_wire_partitions']}")
    print(f"  6-way proof_xcheck_issues = {counts['proof_xcheck_issues']}")
    print(f"  Root-cause clusters       = {len(sorted_clusters)}")
    for c in sorted_clusters[:20]:
        print(f"    [{c['classification']}] x{c['count']:<4} fp={c['fingerprint']} {c['op']} ({c['hint']}) -> {c['diff_path']}")
    print(f"  Full report written to {args.report}")
    return 1 if counts["RS_OUTLIER"] > 0 else 0


if __name__ == "__main__":
    raise SystemExit(main())
