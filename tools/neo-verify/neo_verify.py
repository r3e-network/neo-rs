#!/usr/bin/env python3
"""Unified multi-subcommand verification entry point (`tools/neo-verify`).

Consolidates `tools/parity-oracle`, `tools/state-root-diff`, and
`tools/validation-diff` behind one consistent CLI without breaking any existing
tool script or CI job.
"""

from __future__ import annotations

import argparse
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
PARITY_SCRIPT = ROOT / "tools" / "parity-oracle" / "run_parity_suite.py"
THREE_WAY_SCRIPT = ROOT / "tools" / "parity-oracle" / "run_3way_check.py"
STATE_ROOT_SCRIPT = ROOT / "tools" / "state-root-diff" / "diff_state_roots.py"
VALIDATION_SCRIPT = ROOT / "tools" / "validation-diff" / "diff_runner.py"


def _run(cmd: list[str]) -> int:
    print(f"[neo-verify] running: {' '.join(cmd)}", flush=True)
    return subprocess.call(cmd, cwd=ROOT)


def main() -> int:
    parser = argparse.ArgumentParser(
        prog="neo-verify",
        description="Unified Neo-RS differential verification runner",
    )
    sub = parser.add_subparsers(dest="command", required=True)

    p_parity = sub.add_parser(
        "parity",
        help="Run official Neo C# v3.11.3 vs neo-rs differential oracle suite",
    )
    p_parity.add_argument("--suite", default="all")
    p_parity.add_argument("--fuzz-count", type=int, default=5000)
    p_parity.add_argument("--seed", type=int, default=20261216)
    p_parity.add_argument("--release", action="store_true")

    p_3way = sub.add_parser(
        "3way",
        help="Run 3-way Neo C# v3.11.3 vs neo-go v0.124.0 vs neo-rs differential runner",
    )
    p_3way.add_argument("--fuzz-count", type=int, default=3000)
    p_3way.add_argument("--seed", type=int, default=20261219)
    p_3way.add_argument("--release", action="store_true")

    sub.add_parser(
        "state-root",
        help="Run StateRoot differential comparison helper (when fixtures are present)",
    )
    sub.add_parser(
        "validation",
        help="Run transaction/block validation differential runner",
    )
    p_list = sub.add_parser("list", help="List available verification suites and status")
    p_list.add_argument("--check", action="store_true")

    args = parser.parse_args()
    if args.command == "list":
        for label, path in [
            ("parity-oracle", PARITY_SCRIPT),
            ("3way-check", THREE_WAY_SCRIPT),
            ("state-root-diff", STATE_ROOT_SCRIPT),
            ("validation-diff", VALIDATION_SCRIPT),
        ]:
            status = "ready" if path.exists() else "missing"
            print(f"{label:16} {status:8} {path}")
        if args.check and not all(
            p.exists()
            for p in (PARITY_SCRIPT, THREE_WAY_SCRIPT, STATE_ROOT_SCRIPT, VALIDATION_SCRIPT)
        ):
            return 1
        return 0

    if args.command == "parity":
        cmd = [
            sys.executable,
            str(PARITY_SCRIPT),
            "--suite",
            args.suite,
            "--fuzz-count",
            str(args.fuzz_count),
            "--seed",
            str(args.seed),
        ]
        if args.release:
            cmd.append("--release")
        return _run(cmd)

    if args.command == "3way":
        cmd = [
            sys.executable,
            str(THREE_WAY_SCRIPT),
            "--fuzz-count",
            str(args.fuzz_count),
            "--seed",
            str(args.seed),
        ]
        if args.release:
            cmd.append("--release")
        return _run(cmd)

    if args.command == "state-root":
        return _run([sys.executable, str(STATE_ROOT_SCRIPT)])

    if args.command == "validation":
        return _run([sys.executable, str(VALIDATION_SCRIPT)])

    return 2


if __name__ == "__main__":
    raise SystemExit(main())
