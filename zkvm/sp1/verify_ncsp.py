#!/usr/bin/env python3
"""Offline NCSP v4 contract-state verification for a receiving operator.

Use trusted local binaries and independently approved pins. Never take anchors
from the prover. This command does not import a package or certify its history.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import struct
import subprocess
import sys
import tempfile


SCOPE = "contract_state_only"
INDEX_SECTIONS = {9: "application_logs", 10: "tokens_tracker", 11: "state_reads"}
MAX_SHARDS = 131072
MAX_ROWS = 8192
MAX_REPORT = 64 * 1024
MAX_POLICY = 64 * 1024
MAX_PROOF = 128 * 1024 * 1024
MAX_VERIFIER = 512 * 1024 * 1024


class VerificationError(Exception):
    pass


def require(condition, reason):
    if not condition:
        raise VerificationError(reason)


def uint(value, maximum, minimum=0):
    require(type(value) is int and minimum <= value <= maximum, "invalid count or height")
    return value


def number(text, maximum, minimum=0):
    require(re.fullmatch(r"[0-9]{1,10}", text), "expected an unsigned decimal integer")
    return uint(int(text), maximum, minimum)


def digest(value, prefix=""):
    require(isinstance(value, str) and re.fullmatch(prefix + r"[0-9a-fA-F]{64}", value),
            "expected a 32-byte hex digest" + (" with 0x prefix" if prefix else ""))
    return value.lower()


def unique_object(pairs):
    result = dict(pairs)
    require(len(result) == len(pairs), "duplicate field in local tool report")
    return result


def run_json(command, work, name):
    # The verifier needs no wallet, network settings, keys or proving credentials.
    env = {key: str(work) for key in ("HOME", "TMPDIR", "TMP", "TEMP", "USERPROFILE")}
    if os.name == "nt":
        env["SystemRoot"] = os.environ["SystemRoot"]
    result = subprocess.run(command, cwd=work, env=env, stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, check=False)
    require(result.returncode == 0, name + " failed")
    require(len(result.stdout) <= MAX_REPORT, name + " report exceeds 64 KiB")
    report = json.loads(result.stdout.decode("utf-8"), object_pairs_hook=unique_object)
    require(isinstance(report, dict), name + " did not return a JSON object")
    return report


def policy_proofs(args):
    """Match the node's indexed/policy/sp1.rs file checks before and after verification."""
    def check_file(path):
        try:
            info = path.lstat()
        except FileNotFoundError as exc:
            raise VerificationError(f"missing proof file {path.name}") from exc
        require(stat.S_ISREG(info.st_mode) and 1 <= info.st_size <= MAX_PROOF,
                "expected a nonempty regular proof file of at most 128 MiB")

    if args.proof:
        check_file(args.proof)
        return None

    # The host opens only its planned parts. The importer counts every
    # .proof entry, including stale parts from earlier plans.
    target = args.write_node_policy
    require(target.suffix != ".proof" or not target.parent.samefile(args.proofs),
            "the policy file would add a proof to the shard directory")
    count = 0
    with os.scandir(args.proofs) as entries:
        for entry in entries:
            if Path(entry.name).suffix == ".proof":
                count += 1
                require(count <= MAX_SHARDS, "too many shard proof files")
    require(count > 0, "missing shard proof files")
    for i in range(count):
        check_file(args.proofs / f"part-{i:06}.proof")
    return count


def inputs(argv):
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    for arg, help_text in [
        ("node", "Trusted local neo-node executable"),
        ("host", "Trusted local neo-zk-ncsp-host executable"),
        ("package", "Signed .ncsp file with its adjacent .sig file"),
        ("operator-key", "Independent ML-DSA-65 public key file, 3904 hex characters"),
    ]:
        parser.add_argument("--" + arg, required=True, type=Path, help=help_text)
    parser.add_argument("--package-sha256", required=True, help="Approved file SHA-256, 64 hex digits")
    parser.add_argument("--expect-id", help="Optional additional logical snapshot ID, 64 hex digits")
    parser.add_argument("--expect-index", action="append", metavar="NAME=HEX",
                        help="Compare a section SHA-256 outside the proof. Use once per index ("
                             + ", ".join(INDEX_SECTIONS.values()) + ").")
    parser.add_argument("--network", required=True, help="Decimal network magic")
    parser.add_argument("--genesis", required=True, help="Genesis hash, Neo RPC format")
    parser.add_argument("--block-hash", required=True, help="Authenticated checkpoint block hash")
    parser.add_argument("--trusted-state-root", required=True, metavar="HEIGHT:0xROOT")
    parser.add_argument("--expected-vkey", required=True, help="Approved SP1 program key including 0x")
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--proof", type=Path, help="Single-frame proof file")
    group.add_argument("--proofs", type=Path, help="Complete directory of part-NNNNNN.proof files")
    parser.add_argument("--rows-per-shard", help="Subtree row limit for --proofs (1..8192, default 8192)")
    parser.add_argument("--write-node-policy", type=Path, metavar="FILE",
                        help="Create a new local import policy only after full proof verification")
    parser.add_argument("--root-authority", choices=("state_validator", "pinned_checkpoint"),
                        help="For --write-node-policy only. Default state_validator. "
                             "Use pinned_checkpoint only with a trusted, independently replayed checkpoint.")
    args = parser.parse_args(argv)
    if args.write_node_policy is None:
        require(args.root_authority is None, "--root-authority requires --write-node-policy")
    else:
        args.root_authority = args.root_authority or "state_validator"
        args.write_node_policy = args.write_node_policy.absolute()
        require(not os.path.lexists(args.write_node_policy), "node policy file already exists")
        require(args.write_node_policy.parent.is_dir(), "node policy directory does not exist")
    args.network = number(args.network, 2**32 - 1)
    height, _, root = args.trusted_state_root.partition(":")
    args.height = number(height, 2**32 - 1, 1)
    args.root = digest(root, "0x")
    args.genesis = digest(args.genesis, "0x")
    args.block_hash = digest(args.block_hash, "0x")
    args.expected_vkey = digest(args.expected_vkey, "0x")
    args.package_sha256 = digest(args.package_sha256)
    if args.expect_id is not None:
        args.expect_id = digest(args.expect_id)
    args.index_pins = {}
    for pin in args.expect_index or ():
        name, sep, value = pin.partition("=")
        require(sep and name in INDEX_SECTIONS.values(), "expected a supported --expect-index NAME=HEX")
        require(name not in args.index_pins, "duplicate --expect-index name")
        args.index_pins[name] = digest(value)
    if args.proofs:
        require(args.proofs.is_dir(), "expected a proof directory")
        limit = args.rows_per_shard if args.rows_per_shard is not None else str(MAX_ROWS)
        args.rows_per_shard = number(limit, MAX_ROWS, 1)
    else:
        require(args.rows_per_shard is None, "--rows-per-shard requires --proofs")
        require(args.proof.is_file(), "expected a proof file")
    for path in [args.node, args.host, args.package, Path(str(args.package) + ".sig"), args.operator_key]:
        require(path.is_file(), "missing local executable, package, signature or public key")
    if args.write_node_policy:
        pins = [args.genesis, args.block_hash, args.root, args.package_sha256, args.expected_vkey,
                *args.index_pins.values()]
        require(all(pin[-64:] != "0" * 64 for pin in pins), "node policy requires nonzero pins")
        args.policy_shards = policy_proofs(args)
    return args


def inspect(args, work, stream):
    with args.operator_key.open("rb") as handle:
        data = handle.read(3907)
    require(re.fullmatch(rb"[0-9a-fA-F]{3904}(?:\r?\n)?", data), "invalid operator public key file")
    key = data.decode("ascii").strip()
    command = [args.node.absolute(), "ncsp", "inspect", "--package", args.package.absolute(),
               "--pubkey", key, "--expect-sha256", args.package_sha256]
    if args.expect_id:
        command.extend(["--expect-id", args.expect_id])
    for name, value in args.index_pins.items():
        command.extend(["--expect-index", f"{name}={value}"])
    if args.proofs:
        command.extend(["--state-stream", stream])
    report = run_json(command, work, "ncsp inspect")
    require(report["schema"] == "neo-rs.ncsp.inspect.v1", "unexpected inspection schema")
    require(digest(report["package_sha256"]) == args.package_sha256, "package SHA-256 mismatch")
    require(digest(report["operator_key_sha256"]) == hashlib.sha256(bytes.fromhex(key)).hexdigest(),
            "operator public key mismatch")
    snapshot_id = digest(report["snapshot_id"])
    require(args.expect_id is None or snapshot_id == args.expect_id, "logical snapshot ID mismatch")
    checks = report["checks"]
    require(checks["operator_signature"] == "ML-DSA-65" and checks["records_checked"] is True
            and all(checks[k] is False for k in ("ledger_checked", "archive_links_checked",
                    "state_root_verified", "execution_replayed", "proof_verified")),
            "unexpected inspection checks")
    history = report["history"]
    require(uint(history["version"], 4) == 4 and report["genesis"] == args.genesis
            and uint(history["network"], 2**32 - 1) == args.network
            and uint(history["height"], 2**32 - 1) == args.height
            and history["block_hash"] == args.block_hash and history["state_root"] == args.root,
            "inspection differs from trusted checkpoint")
    state = report["contract_state"]
    limit = MAX_SHARDS * args.rows_per_shard if args.proofs else MAX_ROWS
    rows = uint(state["rows"], limit, 1)
    if args.write_node_policy and args.proofs:
        require(args.policy_shards <= rows <= args.policy_shards * args.rows_per_shard,
                "insufficient or excess NCSP shard proofs")
    state_digest = digest(state["sha256"])
    sections = report["sections"]
    require(isinstance(sections, list) and len(sections) == 4, "invalid section list")
    matched = {}
    for tag, section in enumerate(sections, 8):
        require(uint(section["tag"], 11) == tag, "invalid section order")
        count = uint(section["rows"], 2**64 - 1, rows if tag == 8 else 0)
        checksum = digest(section["sha256"])
        name = INDEX_SECTIONS.get(tag)
        if name in args.index_pins:
            require(count > 0 and isinstance(history.get(name), dict), f"missing {name} index")
            require(checksum == args.index_pins[name], f"{name} index SHA-256 mismatch")
            matched[name] = {"rows": count, "sha256": checksum}
    if args.index_pins:
        require(checks.get("indexes_matched") == list(matched), "unexpected index checks")

    # Neo RPC hashes are in display order. The NCSJ frame uses wire order.
    def wire(value):
        return bytes.fromhex(value[2:])[::-1]

    header = (struct.pack("<II", 1, args.network) + wire(args.genesis)
              + struct.pack("<I", args.height) + wire(args.block_hash) + wire(args.root)
              + struct.pack("<Q", rows))
    if args.proofs:
        with stream.open("rb") as handle:
            require(handle.read(120) == b"NCSR" + header, "state stream header mismatch")
    if not args.proofs or state["journal"] is not None:
        require(rows <= MAX_ROWS and state["journal"] == (b"NCSJ" + header).hex() + state_digest,
                "unsupported or inconsistent state journal")
    return report, matched


def verify(args, work):
    stream = work / "state.ncsr"
    report, matched = inspect(args, work, stream)
    local = work / "inspect.json"
    local.write_text(json.dumps(report, separators=(",", ":")), encoding="utf-8")
    command = [args.host.absolute()]
    if args.proofs:
        command.extend(["shards", "verify", "--stream", stream, "--proofs", args.proofs.absolute(),
                        "--rows-per-shard", str(args.rows_per_shard)])
    else:
        command.extend(["verify", "--proof", args.proof.absolute()])
    command.extend(["--report", local, "--network", str(args.network), "--genesis", args.genesis,
                    "--block-hash", args.block_hash, "--trusted-state-root", f"{args.height}:{args.root}",
                    "--expected-vkey", args.expected_vkey])
    out = run_json(command, work, "SP1 verification")
    require(out["scope"] == SCOPE and out["verified"] is True
            and digest(out["vkey"], "0x") == args.expected_vkey, "wrong proof scope, key or verdict")
    if args.write_node_policy:
        # Import deserializes strict verdicts and compares canonical values.
        require(out["vkey"] == args.expected_vkey, "noncanonical SP1 program key")
        if args.proofs:
            require(set(out) == {"scope", "verified", "vkey", "height", "state_root", "root_checked",
                                 "rows", "state_sha256", "shards", "verified_shards", "proven_rows",
                                 "generated_shards", "native_rows"}, "unexpected SP1 shard verdict")
        else:
            for name in ("setup_ms", "verify_ms"):
                uint(out[name], 2**64 - 1)
    state = report["contract_state"]
    rows = state["rows"]
    shards = None
    if args.proofs:
        shards = uint(out["shards"], min(rows, MAX_SHARDS), 1)
        require(out["root_checked"] is True and out["state_root"] == args.root
                and uint(out["height"], 2**32 - 1) == args.height
                and out["state_sha256"] == state["sha256"] and uint(out["rows"], rows) == rows,
                "shard checkpoint mismatch")
        require(uint(out["verified_shards"], shards) == shards and uint(out["proven_rows"], rows) == rows
                and rows <= args.rows_per_shard * shards and uint(out["native_rows"], 0) == 0
                and uint(out["generated_shards"], 0) == 0
                and not {"index", "subroot", "journal"}.intersection(out), "incomplete or mixed proof coverage")
        if args.write_node_policy:
            require(shards == args.policy_shards, "verified shard count differs from the proof directory")
        else:
            for i in range(shards):
                require((args.proofs / f"part-{i:06}.proof").is_file(), "missing proof file")
    else:
        require(set(out) <= {"scope", "verified", "vkey", "setup_ms", "verify_ms", "journal"}
                and out["journal"] == state["journal"], "single proof journal or mode mismatch")
    result = {
        "schema": "neo-rs.ncsp.verify.v1", "scope": SCOPE, "verified": True,
        "mode": "shards" if args.proofs else "single", "network": args.network,
        "genesis": args.genesis, "height": args.height, "block_hash": args.block_hash,
        "state_root": args.root, "snapshot_id": report["snapshot_id"],
        "package_sha256": args.package_sha256, "operator_key_sha256": report["operator_key_sha256"],
        "vkey": args.expected_vkey, "state_sha256": state["sha256"], "rows": rows,
        "proven_rows": rows, "verified_shards": shards, "rows_per_shard": args.rows_per_shard,
        "node_args": ["--ncsp-package-sha256", args.package_sha256],
        "limitations": ["anchors_supplied_by_operator", "execution_not_replayed",
                        "history_logs_and_indexes_not_proven", "no_import_performed"],
    }
    if matched:
        result["matched_indexes"] = matched
    return result


def verifier_sha256(path):
    checksum = hashlib.sha256()
    with path.open("rb") as source:
        require(0 < os.fstat(source.fileno()).st_size <= MAX_VERIFIER, "invalid SP1 verifier size")
        while chunk := source.read(1024 * 1024):
            checksum.update(chunk)
    return checksum.hexdigest()


def write_node_policy(args, result, verifier_hash):
    sp1 = {"verifier_sha256": verifier_hash, "expected_vkey": args.expected_vkey}
    if args.proofs:
        sp1.update(proofs=str(args.proofs.absolute()), rows_per_shard=args.rows_per_shard)
    else:
        sp1["proof"] = str(args.proof.absolute())
    policy = {
        "schema": "neo-rs.ncsp.policy.v1", "root_authority": args.root_authority,
        "network": args.network, "genesis": args.genesis, "height": args.height,
        "block_hash": args.block_hash, "state_root": args.root,
        "package_sha256": args.package_sha256,
        "operator_key_sha256": digest(result["operator_key_sha256"]),
        "expected_indexes": args.index_pins, "sp1": sp1,
    }
    # Publish the complete file without replacing a concurrent writer's policy.
    data = (json.dumps(policy, ensure_ascii=False, indent=2) + "\n").encode("utf-8")
    require(len(data) <= MAX_POLICY, "node policy exceeds 64 KiB")
    target = args.write_node_policy
    with tempfile.TemporaryDirectory(dir=target.parent, prefix=".ncsp-policy-") as directory:
        payload = Path(directory) / "policy.json"
        with payload.open("xb") as handle:
            payload.chmod(0o600)
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
        try:
            os.link(payload, target)
        except FileExistsError as exc:
            raise VerificationError("node policy file already exists") from exc
    if os.name == "posix":
        parent = os.open(target.parent, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(parent)
        finally:
            os.close(parent)
    result["node_args"].extend(["--trust-ncsp-indexes", "--trusted-state-root",
                                f"{args.height}:{args.root}", "--ncsp-policy", str(target)])
    print("For import, set NEO_NCSP_SP1_HOST to the absolute path of the same trusted --host "
          "and NEO_NCSP_ML_DSA_PUBKEY to the hex public key from --operator-key.", file=sys.stderr)
    anchors = ("matching roots and block hashes from at least two distinct RPC hosts"
               if args.root_authority == "pinned_checkpoint"
               else "at least one matching RPC anchor and a valid StateValidator witness")
    print(f"Set NEO_NCSP_STATE_ROOT_RPC for the node to obtain {anchors}.", file=sys.stderr)


def main(argv=None):
    try:
        args = inputs(argv)
        if args.root_authority == "pinned_checkpoint":
            print("Use the height, block hash and state root from a trusted machine that independently "
                  "completed replay. A ZKP does not authenticate the chain checkpoint.", file=sys.stderr)
        if args.write_node_policy:
            verifier_hash = verifier_sha256(args.host)
        with tempfile.TemporaryDirectory(prefix="ncsp-verify-") as tmp:
            result = verify(args, Path(tmp).absolute())
        if args.write_node_policy:
            require(verifier_sha256(args.host) == verifier_hash, "local SP1 verifier changed during verification")
            require(policy_proofs(args) == args.policy_shards, "proof directory changed during verification")
            write_node_policy(args, result, verifier_hash)
    except VerificationError as exc:
        print(f"NCSP verification failed: {exc}", file=sys.stderr)
        return 1
    except (OSError, ValueError, TypeError, KeyError, RecursionError) as exc:
        print(f"NCSP verification failed: invalid local input or tool response ({type(exc).__name__})",
              file=sys.stderr)
        return 1
    print(json.dumps(result, separators=(",", ":")))
    return 0


if __name__ == "__main__":
    sys.exit(main())
