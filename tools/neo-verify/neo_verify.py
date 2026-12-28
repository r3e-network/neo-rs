#!/usr/bin/env python3
"""Unified multi-subcommand verification entry point (`tools/neo-verify`).

Consolidates `tools/parity-oracle` and `tools/state-root-diff` behind one
consistent CLI without breaking any existing tool script or CI job.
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


def _run(cmd: list[str]) -> int:
    print(f"[neo-verify] running: {' '.join(cmd)}", flush=True)
    return subprocess.call(cmd, cwd=ROOT)


def main() -> int:
    parser = argparse.ArgumentParser(
        prog="neo-verify",
        description="Unified Neo-RS differential verification runner",
    )
    sub = parser.add_subparsers(dest="command", required=True)

    for command, description, count, seed in (
        ("parity", "Compare Neo C# v3.11.6 and neo-rs", 5000, 20261216),
        ("3way", "Compare Neo C# v3.11.6, neo-go v0.125.0 and neo-rs", 3000, 20261219),
    ):
        runner = sub.add_parser(command, help=description)
        runner.add_argument("--suite", default="all")
        runner.add_argument("--fuzz-count", type=int, default=count)
        runner.add_argument("--seed", type=int, default=seed)
        runner.add_argument("--release", action="store_true")
        runner.add_argument("--rust-exe", type=Path)
        runner.add_argument("--csharp-dll", type=Path)
        runner.add_argument("--report", type=Path)
        if command == "3way":
            runner.add_argument("--go-exe", type=Path)

    roots = sub.add_parser("state-root", help="Compare two JSON fixtures and write a Markdown report")
    roots.add_argument("rust_roots", type=Path)
    roots.add_argument("csharp_roots", type=Path)
    roots.add_argument("report", type=Path)
    p_list = sub.add_parser("list", help="Check for runner scripts, without checking client binaries")
    p_list.add_argument("--check", action="store_true")

    args = parser.parse_args()
    if args.command == "list":
        for label, path in [
            ("parity-oracle", PARITY_SCRIPT),
            ("3way-check", THREE_WAY_SCRIPT),
            ("state-root-diff", STATE_ROOT_SCRIPT),
        ]:
            status = "ready" if path.exists() else "missing"
            print(f"{label:16} {status:8} {path}")
        if args.check and not all(
            p.exists() for p in (PARITY_SCRIPT, THREE_WAY_SCRIPT, STATE_ROOT_SCRIPT)
        ):
            return 1
        return 0

    # Child runners work from the checkout. Keep relative paths meaningful
    # to the caller, including paths that name a report yet to be created.
    if args.command == "state-root":
        fixtures = (args.rust_roots, args.csharp_roots, args.report)
        return _run([sys.executable, str(STATE_ROOT_SCRIPT), *(str(p.absolute()) for p in fixtures)])

    script = PARITY_SCRIPT if args.command == "parity" else THREE_WAY_SCRIPT
    cmd = [
        sys.executable, str(script), "--suite", args.suite,
        "--fuzz-count", str(args.fuzz_count), "--seed", str(args.seed),
    ]
    if args.release:
        cmd.append("--release")
    for key in ("rust-exe", "csharp-dll", "go-exe", "report"):
        path = getattr(args, key.replace("-", "_"), None)
        if path is not None:
            cmd.extend((f"--{key}", str(path.absolute())))
    return _run(cmd)


if __name__ == "__main__":
    raise SystemExit(main())
