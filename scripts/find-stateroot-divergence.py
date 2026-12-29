#!/usr/bin/env python3
"""
Locate a persistent state-root divergence between two running RPC nodes.
Binary search assumes the roots stay different after the first mismatch.
For an exhaustive check use validate-state-roots.py.

Usage:
    python3 scripts/find-stateroot-divergence.py
    python3 scripts/find-stateroot-divergence.py \
        --local http://127.0.0.1:10332 \
        --reference http://seed1.neo.org:10332 \
        --max-height 10000
"""
from __future__ import annotations

import argparse
import http.client
import json
import sys
import tempfile
import time
from contextlib import closing
from pathlib import Path
from urllib.parse import urlsplit

from ops_safety import (
    checked_state_root, decode_rpc_reply, read_bounded, rpc_endpoint_label, safe_output_path,
    validate_rpc_url,
)


LOCAL_RPC = "http://127.0.0.1:10332"
REFERENCE_RPC = "http://seed1.neo.org:10332"
FALLBACK_SEEDS = [f"http://seed{i}.neo.org:10332" for i in range(2, 6)]


def rpc_call(url: str, method: str, params: list | None = None, timeout: float = 20.0) -> tuple:
    payload = json.dumps({"jsonrpc": "2.0", "method": method, "params": params or [], "id": 1})
    try:
        parsed = urlsplit(validate_rpc_url(url))
        connection = http.client.HTTPSConnection if parsed.scheme == "https" else http.client.HTTPConnection
        route = (parsed.path or "/") + ("?" + parsed.query if parsed.query else "")
        with closing(connection(parsed.hostname, parsed.port, timeout=timeout)) as conn:
            conn.request("POST", route, payload, {"Content-Type": "application/json"})
            response = conn.getresponse()
            if response.status != 200:
                return None, "RPC request failed"
            return decode_rpc_reply(read_bounded(response))
    except (ValueError, OSError, http.client.HTTPException):
        return None, "RPC request failed"


def get_stateroot(url: str, index: int, retries: int = 3) -> str | None:
    for attempt in range(retries):
        root, error = checked_state_root(index, *rpc_call(url, "getstateroot", [index]))
        if error is None:
            return root
        if attempt + 1 < retries:
            time.sleep(0.5 * (attempt + 1))
    return None


def compare(local: str, references: list[str], tip: int, requested: int | None) -> dict:
    """Use each height's first successful comparison for both searching and reporting."""
    end = tip if requested is None else min(tip, requested)
    samples = {}

    def matches(height):
        if height not in samples:
            left = get_stateroot(local, height)
            if left is None:
                raise ValueError(f"local state root unavailable at block {height}")
            for i, url in enumerate(references):
                right = get_stateroot(url, height, retries=1 if i else 2)
                if right is not None:
                    break
            else:
                raise ValueError(f"reference state root unavailable at block {height}")
            samples[height] = {
                "block": height, "local": left, "reference": right, "match": left == right,
                "reference_endpoint": rpc_endpoint_label(url),
            }
            print(f"Block {height}: {'MATCH' if left == right else 'DIFFER'}")
        return samples[height]["match"]

    first = None
    genesis_match = matches(0)
    end_match = matches(end)
    if not genesis_match:
        first = 0
    elif not end_match:
        # Keep a known match below a known mismatch. Probe early heights first.
        low, high = 0, end
        probe = 1
        while probe < high and matches(probe):
            low, probe = probe, probe * 2
        high = min(high, probe)
        while high - low > 1:
            mid = (low + high) // 2
            if matches(mid):
                low = mid
            else:
                high = mid
        first = high

    if first is None:
        note = "Sampled endpoints agree. No conclusion about unsampled heights."
    else:
        # A missing or contradictory observation cannot establish a persistent boundary.
        stop = min(end + 1, 10 if first == 0 else first + 5)
        for height in range(max(0, first - 2), stop):
            matches(height)
        if any(row["match"] != (height < first) for height, row in samples.items()):
            raise ValueError("samples contradict a persistent divergence. Use validate-state-roots.py")
        note = ("Genesis roots differ. Confirm both endpoints use the same network and genesis."
                if first == 0 else "Sampled boundary assumes a persistent mismatch. Check the full range separately.")

    heights = sorted(samples)
    return {
        "first_divergent_block": first,
        "details": [samples[h] for h in heights],
        "local_endpoint": rpc_endpoint_label(local),
        "reference_endpoint": rpc_endpoint_label(references[0]),
        "requested_max_height": requested,
        "local_tip": tip,
        "max_height_searched": end,
        "sampled_heights": heights,
        "note": note,
    }


def main():
    parser = argparse.ArgumentParser(
        description="Locate a persistent state-root divergence using two running RPC nodes. "
                    "This command never starts or stops a node."
    )
    parser.add_argument("--local", default=LOCAL_RPC,
                        help=f"Local RPC endpoint (default: {LOCAL_RPC})")
    parser.add_argument("--reference", help="One reference RPC endpoint (default: MainNet seeds)")
    parser.add_argument("--max-height", type=int, help="Inclusive upper bound (default: local tip)")
    parser.add_argument("--no-start-node", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--repo-dir", type=Path, default=Path(__file__).resolve().parents[1],
                        help="Directory for divergence_result.json (default: repository root)")
    args = parser.parse_args()
    if args.max_height is not None and not 0 <= args.max_height <= 0xFFFFFFFF:
        parser.error("--max-height must be between 0 and 4294967295")

    references = [args.reference] if args.reference is not None else [REFERENCE_RPC, *FALLBACK_SEEDS]
    print(f"Checking local RPC at {rpc_endpoint_label(args.local)}")
    count, error = rpc_call(args.local, "getblockcount", [])
    if error is not None or type(count) is not int or not 1 <= count <= 2**32:
        print("ERROR: No local block count. Start the node separately and check --local.")
        sys.exit(1)

    print(f"Reference: {rpc_endpoint_label(references[0])}")
    try:
        report = compare(args.local, references, count - 1, args.max_height)
        destination = safe_output_path(args.repo_dir / "divergence_result.json")
        with tempfile.TemporaryDirectory(dir=destination.parent) as temp:
            pending = Path(temp) / destination.name
            pending.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
            pending.replace(destination)
    except (ValueError, OSError) as exc:
        print(f"ERROR: {exc}")
        sys.exit(1)

    if report["first_divergent_block"] is not None:
        print(f"FIRST DIVERGENCE AT BLOCK: {report['first_divergent_block']}")
    print(report["note"])
    print(f"Results written to {destination}")


if __name__ == "__main__":
    main()
