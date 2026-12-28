"""Exercise roles, system integration, the local model, Web and explorer."""

import argparse
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
FEATURES = ("mdbx", "admin", "ai-diagnostics", "mcp")
SUITE = "devnet_smoke"
NODE = "neo-node"
GROUPS = {
    "network": ("one_validator", "four_validators", "seven_validators"),
    "roles": (
        "election::committee::fourth_seat_changes_hands_with_three_signatures",
        "election::elected_candidate_joins_and_leaves_without_restarting",
        "election::oracle_follows_designation_changes",
        "election::state_validator_requires_three_of_four_votes",
        "election::state_validator_signs_only_during_designation",
        "oracle::designated_oracle_signs_and_delivers_a_response",
    ),
    "operations": (
        "exchange::events::webhook_delivery_without_websocket",
        "exchange::external_transfer_survives_gateway_restart",
        "exchange::indexed::signed_archive_snapshot_restores_history_and_proofs",
        "exchange::pending_withdrawal_rebroadcasts_after_restart",
        "operator::local_review",
        "signing::manual_approval",
    ),
}


def build():
    # Use the executable paths from this exact Cargo invocation, including a
    # custom target or target-dir. The staged pair can run in a different tree.
    command = [
        "cargo",
        "test",
        "--locked",
        "-p",
        NODE,
        "--features",
        ",".join(FEATURES),
        "--test",
        SUITE,
        "--no-run",
        "--message-format=json-render-diagnostics",
    ]
    result = subprocess.run(command, cwd=ROOT, stdout=subprocess.PIPE, check=True)
    binaries = {}
    for line in result.stdout.splitlines():
        item = json.loads(line)
        if item["reason"] != "compiler-artifact" or not item.get("executable"):
            continue
        name = item["target"]["name"]
        if name not in (NODE, SUITE):
            continue
        if not set(FEATURES).issubset(item["features"]):
            raise SystemExit(f"{name} was built without the required features {FEATURES}")
        binaries[name] = Path(item["executable"]).resolve(strict=True)
    if binaries.keys() != {NODE, SUITE}:
        raise SystemExit("Cargo did not build the node and private network test program")
    return binaries


def check_inventory(listing):
    suffix = ": test"
    tests = {line[: -len(suffix)] for line in listing.splitlines() if line.endswith(suffix)}
    expected = {test for group in GROUPS.values() for test in group}
    if tests != expected:
        raise SystemExit(
            f"Private network tests changed. Missing: {sorted(expected - tests)}. "
            f"Assign to a group: {sorted(tests - expected)}"
        )


def run(node, suite, group=None):
    check_inventory(subprocess.check_output([suite, "--ignored", "--list"], text=True))
    # A single test can start a supervisor plus seven validator processes.
    # Leave room for other work on large hosts and serialize the networks.
    env = os.environ.copy()
    env.setdefault("RAYON_NUM_THREADS", "2")
    env.setdefault("TOKIO_WORKER_THREADS", "2")
    if group in (None, "recovery"):
        injection = ["--require-injection"] if group or sys.platform in ("win32", "linux") else []
        for script, options in (("test_consensus_recovery.py", injection),
                                ("test_consensus_quorum.py", ["--prepared-minority"])):
            subprocess.run(
                [sys.executable, "-B", ROOT / "scripts" / script, "--binary", node, *options],
                env=env,
                check=True,
            )
        if group:
            return
    selection = ["--exact", *GROUPS[group]] if group else []
    subprocess.run(
        [suite, "--ignored", "--test-threads=1", *selection],
        cwd=ROOT,
        env={**env, "NEO_TEST_AGENT_PYTHON": sys.executable, "NEO_TEST_NODE_BINARY": str(node)},
        check=True,
    )
    if group in (None, "network"):
        subprocess.run(
            [sys.executable, "-B", ROOT / "scripts/test_devnet_explorer.py", node, "--agent"],
            env=env,
            check=True,
        )
    if group in (None, "operations"):
        for script in ("test_node_system.py", "test_agent.py", "test_autoupgrade.py"):
            subprocess.run(
                [sys.executable, "-B", ROOT / "scripts" / script, "--binary", node],
                env=env,
                check=True,
            )
        subprocess.run(
            [sys.executable, "-B", ROOT / "scripts/test_admin_console.py", node, "--check-busy-ports"],
            env=env,
            check=True,
        )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--stage", type=Path, help="copy only the two Linux CI binaries")
    modes.add_argument("--prepared", type=Path, help="run the staged Linux binaries")
    parser.add_argument("--group", choices=[*GROUPS, "recovery"], help="run a subset on an isolated worker")
    args = parser.parse_args()
    if args.stage and args.group:
        parser.error("--stage only builds binaries, omit --group")
    if args.prepared:
        directory = args.prepared.resolve()
        for name in (NODE, SUITE):
            path = directory / name
            if not path.is_file() or not os.access(path, os.X_OK):
                parser.error(f"--prepared requires an executable {path}")
        run(directory / NODE, directory / SUITE, args.group)
        return
    binaries = build()
    if args.stage:
        args.stage.mkdir()
        for name, source in binaries.items():
            shutil.copy2(source, args.stage / name)
        # Keep the original mount hint for existing CI callers.
        print(binaries[NODE].parent)
    else:
        run(binaries[NODE], binaries[SUITE], args.group)


if __name__ == "__main__":
    main()
