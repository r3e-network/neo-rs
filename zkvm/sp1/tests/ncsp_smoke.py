"""Check the public fixture from the signed_archive_snapshot devnet integration test.

Test only. The fixture supplies its own operator key and simulated anchors.
Never take those from the package provider in production.
"""
import argparse
import hashlib
import json
from pathlib import Path
import re
import struct
import subprocess
import tempfile


def require(condition, message):
    if not condition:
        raise ValueError(message)


def run(args, data=None, reject=None):
    result = subprocess.run(args, input=data or b"", capture_output=True, check=False)
    if reject is not None:
        require(result.returncode != 0 and b'"verified":true' not in result.stdout,
                "accepted an invalid fixture")
        require(reject in result.stderr, "unexpected error: " + result.stderr[-360:].decode(errors="replace"))
        return
    require(result.returncode == 0, result.stderr[-360:].decode(errors="replace"))
    return result.stdout


def load(path):
    return json.loads(path.read_bytes())


def rpc_hash(value):
    return "0x" + value[::-1].hex()


def program_key(value):
    # Match verify_ncsp.py before inspection or CPU proving starts.
    if not re.fullmatch(r"0x[0-9a-fA-F]{64}", value):
        raise argparse.ArgumentTypeError("expected 0x followed by 64 hex digits")
    return value.lower()


def check_shards(args, work, command, report, frame, anchor):
    state = work / "state.ncsr"
    raw = run([*command, "--state-stream", state])
    require(json.loads(raw) == report, "shard inspection mismatch")
    require(state.read_bytes() == b"NCSR" + frame[4:], "NCSR row mismatch")
    local = work / "local.json"
    local.write_bytes(raw)
    root = anchor["root"]
    # Force a real split. The devnet normally has 59 rows, partitioned into 1 + 58.
    limit = int(report["contract_state"]["rows"]) - 1
    host = [args.host, "shards"]
    inputs = [
        "--stream", state, "--report", local, "--rows-per-shard", str(limit),
        "--network", str(anchor["network"]), "--genesis", anchor["genesis"],
        "--block-hash", anchor["block_hash"],
        "--trusted-state-root", f"{root['index']}:{root['roothash']}",
    ]
    plan = json.loads(run([*host, "plan", *inputs, "--native"]))
    require(plan["shards"] >= 2 and plan["root_checked"] and not plan["verified"],
            "native check incorrectly marked as proven")
    pins = ["--expected-vkey", args.shard_vkey]
    flags = [*inputs, *pins, "--proofs", args.shard_proofs]
    if args.prove:
        run([*host, "prove", *flags])
    out = json.loads(run([*host, "verify", *flags]))
    require(out["verified"] and out["root_checked"] and out["native_rows"] == 0
            and out["proven_rows"] == limit + 1 and out["verified_shards"] == plan["shards"]
            and out["state_root"] == root["roothash"] and out["vkey"] == args.shard_vkey,
            "incomplete subtree proof")
    if args.negative:
        subset = work / "partial"
        subset.mkdir()
        partial = [*host, "verify", *inputs, *pins, "--proofs", subset]
        run([*partial, "--native-rest"], reject=b"no proofs verified")
        # Reuse existing files without creating a CPU proof. A successful
        # single-shard result must not claim to verify the aggregate.
        one = json.loads(run([*host, "prove", *flags, "--index", "0"]))
        require(one["generated_shards"] == 0 and one["verified_shards"] == 1
                and one["scope"] == "contract_state_shard_only" and one["index"] == 0
                and not one["verified"] and not one["root_checked"],
                "unexpected single-shard resume")
        resumed = json.loads(run([*host, "prove", *flags]))
        require(resumed == out and resumed["generated_shards"] == 0,
                "failed to reuse the existing proofs")
        first = subset / "part-000000.proof"
        first.write_bytes((args.shard_proofs / first.name).read_bytes())
        run(partial, reject=b"missing proof for shard 1")
        mixed = json.loads(run([*partial, "--native-rest"]))
        require(mixed["root_checked"] and not mixed["verified"] and mixed["native_rows"] > 0,
                "partial proof reported complete")
        first.write_bytes((args.shard_proofs / "part-000001.proof").read_bytes())
        run([*partial, "--native-rest"], reject=b"journal differs")
        wrong = [*host, "verify", *flags]
        wrong[wrong.index("--expected-vkey") + 1] = args.expected_vkey
        run(wrong, reject=b"shard program key mismatch")
        changed = bytearray(state.read_bytes())
        # Preserve frame structure and change one value byte.
        offset = 120
        while offset < len(changed):
            key_len, value_len = struct.unpack_from("<II", changed, offset)
            offset += 8 + key_len
            if value_len:
                changed[offset] ^= 1
                break
        state.write_bytes(changed)
        run([*host, "plan", *inputs], reject=b"rows differ from local")
    return out


def check(args, work):
    src = args.fixture.resolve(strict=True)
    anchor = load(src / "anchor.json")
    root = anchor["root"]
    require(root["index"] > 0 and root["witnesses"], "missing devnet checkpoint")
    original = load(src / "inspect.json")
    command = [
        args.node, "ncsp", "inspect", "--package", src / "archive.ncsp",
        "--pubkey", (src / "operator.pub").read_text(encoding="ascii").strip(),
        "--expect-id", original["snapshot_id"],
    ]
    state = work / "state.ncsi"
    raw = run([*command, "--state-input", state])
    report = json.loads(raw)
    require(report == original and not report["checks"]["proof_verified"], "inspection changed")
    frame = state.read_bytes()
    require(frame == (src / "state.ncsi").read_bytes(), "proof input changed")
    require(frame[:8] == b"NCSI\x01\0\0\0", "wrong NCSI version")
    require(struct.unpack_from("<I", frame, 8)[0] == anchor["network"], "wrong network")
    require(struct.unpack_from("<I", frame, 44)[0] == root["index"], "wrong height")
    for offset, key in [(12, anchor["genesis"]), (48, anchor["block_hash"]), (80, root["roothash"])]:
        require(rpc_hash(frame[offset:offset + 32]) == key, "wrong checkpoint hash")
    digest = hashlib.sha256(b"neo-rs:NCSP:contract-state:v1\0" + frame[120:] + frame[112:120])
    journal = (b"NCSJ" + frame[4:120] + digest.digest()).hex()
    require(journal == report["contract_state"]["journal"], "wrong state journal")

    if args.prove:
        created = json.loads(run([args.host, "prove", "--input", state,
                                  "--compressed", "--out", args.proof]))
        require(created["verified"] and created["journal"] == journal, "proving failed")
    verify = [
        args.host, "verify", "--proof", args.proof, "--expected-vkey", args.expected_vkey,
        "--network", str(anchor["network"]), "--genesis", anchor["genesis"],
        "--block-hash", anchor["block_hash"],
        "--trusted-state-root", f"{root['index']}:{root['roothash']}",
    ]
    result = json.loads(run(verify, raw))
    require(result["verified"] and result["scope"] == "contract_state_only", "unverified")
    require(result["journal"] == journal and result["vkey"] == args.expected_vkey, "proof mismatch")
    shards = check_shards(args, work, command, report, frame, anchor) if args.shard_proofs else None
    count = 0
    if args.negative:
        def wrong(option, arg, error):
            cmd = verify.copy()
            cmd[cmd.index(option) + 1] = arg
            run(cmd, raw, reject=error)

        cases = [
            ("--expected-vkey", "0x" + "00" * 32, b"program key mismatch"),
            ("--network", str(anchor["network"] ^ 1), b"network mismatch"),
            ("--genesis", anchor["block_hash"], b"genesis mismatch"),
            ("--block-hash", anchor["genesis"], b"block hash mismatch"),
            ("--trusted-state-root", f"{root['index'] + 1}:{root['roothash']}", b"height mismatch"),
            ("--trusted-state-root", f"{root['index']}:{anchor['genesis']}", b"root mismatch"),
        ]
        for option, bad, reason in cases:
            wrong(option, bad, reason)
        report["contract_state"]["journal"] = journal[:-2] + f"{int(journal[-2:], 16) ^ 1:02x}"
        run(verify, json.dumps(report).encode(), reject=b"differs from local NCSP inspection")
        bad_proof = work / "malformed.proof"
        blob = args.proof.read_bytes()
        for variant in [blob[:-20], blob + b"x"]:
            bad_proof.write_bytes(variant)
            wrong("--proof", bad_proof, b"")
        altered = bytearray(frame)
        altered[-1] ^= 1
        state.write_bytes(altered)
        run([args.host, "execute", "--input", state], reject=b"state root mismatch")
        run([*command[:-1], "00" * 32], reject=b"snapshot ID mismatch")
        count = len(cases) + 5 + (6 if shards else 0)
    print(json.dumps({
        "fixture_only": True, "height": root["index"], "snapshot_id": original["snapshot_id"],
        "rows": original["contract_state"]["rows"], "scope": result["scope"],
        "vkey": result["vkey"], "verified": True, "setup_ms": result["setup_ms"],
        "verify_ms": result["verify_ms"], "negative_checks": count,
        "shard_verification": shards,
    }, indent=2))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--node", type=Path, required=True)
    parser.add_argument("--host", type=Path, required=True)
    parser.add_argument("--fixture", type=Path, required=True)
    parser.add_argument("--proof", type=Path, required=True)
    parser.add_argument("--expected-vkey", required=True, type=program_key)
    parser.add_argument("--prove", action="store_true", help="create a new CPU proof before verification")
    parser.add_argument("--negative", action="store_true", help="also exercise the rejection paths")
    parser.add_argument("--shard-proofs", type=Path, help="also check a forced split of the same state")
    parser.add_argument("--shard-vkey", type=program_key, help="separately approved NCSF program key")
    args = parser.parse_args()
    if bool(args.shard_vkey) != bool(args.shard_proofs):
        parser.error("--shard-proofs and --shard-vkey must be set together")
    args.node = args.node.resolve(strict=True)
    args.host = args.host.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="ncsp-smoke-") as path:
        check(args, Path(path))


if __name__ == "__main__":
    main()
