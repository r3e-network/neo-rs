"""Check the public fixture from the signed_archive_snapshot devnet integration test.

Test only. The fixture supplies its own operator key and simulated anchors.
Never take those from the package provider in production.
"""
import argparse
import hashlib
import json
from pathlib import Path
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
        count = len(cases) + 5
    print(json.dumps({
        "fixture_only": True, "height": root["index"], "snapshot_id": original["snapshot_id"],
        "rows": original["contract_state"]["rows"], "scope": result["scope"],
        "vkey": result["vkey"], "verified": True, "setup_ms": result["setup_ms"],
        "verify_ms": result["verify_ms"], "negative_checks": count,
    }, indent=2))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--node", type=Path, required=True)
    parser.add_argument("--host", type=Path, required=True)
    parser.add_argument("--fixture", type=Path, required=True)
    parser.add_argument("--proof", type=Path, required=True)
    parser.add_argument("--expected-vkey", required=True)
    parser.add_argument("--prove", action="store_true", help="create a new CPU proof before verification")
    parser.add_argument("--negative", action="store_true", help="also exercise the rejection paths")
    args = parser.parse_args()
    args.node = args.node.resolve(strict=True)
    args.host = args.host.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="ncsp-smoke-") as path:
        check(args, Path(path))


if __name__ == "__main__":
    main()
