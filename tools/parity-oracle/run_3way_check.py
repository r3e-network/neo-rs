#!/usr/bin/env python3
"""
3-way differential parity runner:
  Neo C# v3.11.3 (csharp-oracle)  vs  neo-go v0.124.0 (go-oracle)  vs  neo-rs (neo-parity-oracle)

Supports all core execution ops: native_surface, exec_script, exec_block, exec_blocks, parse_manifest.
Classifies divergences into:
  - neo-rs bug (differs from C# v3.11.3)
  - neo-go divergence (differs from C# v3.11.3 while neo-rs matches C#)
  - 3-way divergence (all three disagree)
"""

from __future__ import annotations

import argparse
import json
import os
import random
import sys
import time
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import run_parity_suite as rps  # noqa: E402

GO_EXE = HERE / "go-oracle" / ("go-oracle.exe" if os.name == "nt" else "go-oracle")
REPORT_3WAY = HERE / "last_3way_report.json"

SUPPORTED_OPS = {"native_surface", "exec_script", "exec_block", "exec_blocks", "parse_manifest"}


def normalize_for_3way(op: str, resp: dict[str, Any], req: dict[str, Any] | None = None) -> dict[str, Any]:
    """Compare consensus-critical fields; ignore human-readable fault message strings and harness metadata."""
    out = dict(resp)
    if "fault" in out and out["fault"] is not None:
        out["fault"] = "<FAULT>"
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
        norm_blocks = []
        for b in out["per_block"]:
            bc = dict(b)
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
    return out


def strip_fault_details(diff: str | None) -> bool:
    return diff is None


def run_case(
    cs: rps.Worker,
    go: rps.Worker,
    rs: rps.Worker,
    suite: str,
    name: str,
    req: dict[str, Any],
    buckets: dict[str, list[dict[str, Any]]],
    counts: dict[str, int],
) -> None:
    counts["total"] += 1
    r_cs = cs.call(req)
    r_go = go.call(req)
    r_rs = rs.call(req)

    if "harness_error" in r_go:
        counts["go_harness_err"] += 1
        if len(buckets["go_harness_error"]) < 30:
            buckets["go_harness_error"].append(
                {"suite": suite, "name": name, "error": r_go["harness_error"]}
            )
        return

    n_cs = normalize_for_3way(req["op"], r_cs, req)
    n_go = normalize_for_3way(req["op"], r_go, req)
    n_rs = normalize_for_3way(req["op"], r_rs, req)

    d_rs = rps.first_diff(n_cs, n_rs)
    d_go = rps.first_diff(n_cs, n_go)

    if d_rs is None and d_go is None:
        counts["all_match"] += 1
        return
    if d_rs is not None and d_go is None:
        counts["rs_only_diff"] += 1
        buckets["rs_diff"].append(
            {"suite": suite, "name": name, "diff": d_rs, "req_op": req["op"]}
        )
    elif d_rs is None and d_go is not None:
        counts["go_only_diff"] += 1
        if len(buckets["go_diff"]) < 100:
            buckets["go_diff"].append(
                {
                    "suite": suite,
                    "name": name,
                    "diff": d_go,
                    "req_op": req["op"],
                    "hardfork": req.get("hardfork"),
                    "script_hex": req.get("script_hex", "")[:160],
                }
            )
    else:
        counts["both_diff"] += 1
        if len(buckets["both_diff"]) < 50:
            buckets["both_diff"].append(
                {"suite": suite, "name": name, "diff_rs": d_rs, "diff_go": d_go, "req_op": req["op"]}
            )


def main() -> int:
    parser = argparse.ArgumentParser(description="3-way C# v3.11.3 vs neo-go v0.124.0 vs neo-rs differential runner")
    parser.add_argument("--fuzz-count", type=int, default=3000)
    parser.add_argument("--seed", type=int, default=20261219)
    parser.add_argument("--release", action="store_true")
    args = parser.parse_args()

    rust_exe = rps.RUST_EXE_RELEASE if args.release else rps.RUST_EXE_DEBUG
    if not rps.CSHARP_DLL.exists():
        print(f"Missing C# oracle: {rps.CSHARP_DLL}", file=sys.stderr)
        return 2
    if not GO_EXE.exists():
        print(f"Missing Go oracle: {GO_EXE}", file=sys.stderr)
        return 2
    if not rust_exe.exists():
        print(f"Missing Rust oracle: {rust_exe}", file=sys.stderr)
        return 2

    cs = rps.Worker(["dotnet", str(rps.CSHARP_DLL)], "csharp-oracle")
    go = rps.Worker([str(GO_EXE)], "go-oracle")
    rs = rps.Worker([str(rust_exe)], "neo-parity-oracle")

    buckets: dict[str, list[dict[str, Any]]] = {
        "rs_diff": [],
        "go_diff": [],
        "both_diff": [],
        "go_harness_error": [],
    }
    counts = {
        "total": 0,
        "all_match": 0,
        "rs_only_diff": 0,
        "go_only_diff": 0,
        "both_diff": 0,
        "go_harness_err": 0,
    }
    t0 = time.time()
    rng = random.Random(args.seed)

    # Capture every supported op produced by rps's systematic suites by running rps against
    # cs while logging all requests, then replaying against go & rs!
    class LoggingProxy:
        def __init__(self) -> None:
            self.reqs: list[tuple[str, dict[str, Any]]] = []

        def call(self, payload: dict[str, Any]) -> dict[str, Any]:
            resp = cs.call(payload)
            if payload.get("op") in SUPPORTED_OPS:
                self.reqs.append((payload["op"], payload))
            return resp

    try:
        # 1. Native surface across all hardforks
        for hf in rps.ALL_HARDFORKS:
            run_case(
                cs,
                go,
                rs,
                "native-surface",
                f"hardfork={hf}",
                {"op": "native_surface", "hardfork": hf},
                buckets,
                counts,
            )

        # Fetch hashes for scripted tests
        ns = cs.call({"op": "native_surface", "hardfork": "huyao"})
        hashes = {c["name"]: rps.uint160_from_hex_display(c["hash"]) for c in ns["contracts"]}

        # 2. Systematic opcode, syscall, native, hardfork-matrix, manifest-codec, block-persist suites
        # Collect exact payloads via proxy worker without failing on rps's internal compare_case.
        saved_reqs: list[tuple[str, dict[str, Any]]] = []

        class CaptureWorker:
            def __init__(self, inner: rps.Worker, record: bool) -> None:
                self.inner = inner
                self.record = record

            def call(self, payload: dict[str, Any]) -> dict[str, Any]:
                res = self.inner.call(payload)
                if self.record and payload.get("op") in SUPPORTED_OPS:
                    saved_reqs.append((payload["op"], payload))
                return res

        cap_cs = CaptureWorker(cs, True)
        cap_rs = CaptureWorker(rs, False)
        dummy_fails: list[dict[str, Any]] = []
        rps._NATIVE_HASH_TO_NAME.clear()
        rps._NATIVE_HASH_TO_NAME.update({v: k for k, v in hashes.items()})
        rps.suite_opcodes(cap_cs, cap_rs, dummy_fails)
        rps.suite_syscalls(cap_cs, cap_rs, hashes, dummy_fails)
        rps.suite_natives(cap_cs, cap_rs, hashes, dummy_fails)
        rps.suite_hardfork_matrix(cap_cs, cap_rs, hashes, dummy_fails)
        rps.suite_manifest_codec(cap_cs, cap_rs, dummy_fails)
        rps.suite_block_persist(cap_cs, cap_rs, hashes, dummy_fails)
        rps.suite_fuzz(cap_cs, cap_rs, hashes, args.fuzz_count, args.seed, dummy_fails)

        print(f"Captured {len(saved_reqs)} requests from systematic+fuzz suites; running 3-way check...")
        for idx, (op, req) in enumerate(saved_reqs):
            run_case(cs, go, rs, op, f"case_{idx}", req, buckets, counts)
            if (idx + 1) % 2000 == 0:
                print(
                    f"  progress {idx+1}/{len(saved_reqs)}: match={counts['all_match']} "
                    f"rs_diff={counts['rs_only_diff']} go_diff={counts['go_only_diff']} "
                    f"both_diff={counts['both_diff']} go_err={counts['go_harness_err']}"
                )
    finally:
        cs.close()
        go.close()
        rs.close()

    elapsed = time.time() - t0
    report = {
        "elapsed_seconds": round(elapsed, 2),
        "seed": args.seed,
        "fuzz_count": args.fuzz_count,
        "counts": counts,
        "rs_diff": buckets["rs_diff"],
        "go_diff_sample": buckets["go_diff"],
        "both_diff_sample": buckets["both_diff"],
        "go_harness_error_sample": buckets["go_harness_error"],
    }
    REPORT_3WAY.write_text(json.dumps(report, indent=2), encoding="utf-8")

    print("\n=== 3-Way Parity Summary (C# v3.11.3 vs neo-go v0.124.0 vs neo-rs) ===")
    for k, v in counts.items():
        print(f"  {k:<18} {v}")
    print(f"  elapsed            {elapsed:.2f}s")
    if buckets["rs_diff"]:
        print("\nFirst 5 neo-rs divergences (vs C# v3.11.3):")
        for item in buckets["rs_diff"][:5]:
            print(f"  [{item['suite']}] {item['name']}: {item['diff']}")
    if buckets["go_diff"]:
        print("\nFirst 10 neo-go v0.124.0 divergences (C# == neo-rs != neo-go):")
        for item in buckets["go_diff"][:10]:
            print(f"  [{item['suite']}] {item['name']} ({item.get('hardfork')}): {item['diff']}")
    if buckets["go_harness_error"]:
        print("\nFirst 5 go-oracle harness errors:")
        for item in buckets["go_harness_error"][:5]:
            print(f"  [{item['suite']}] {item['name']}: {item['error']}")
    return 1 if (counts["rs_only_diff"] > 0 or counts["both_diff"] > 0) else 0


if __name__ == "__main__":
    raise SystemExit(main())
