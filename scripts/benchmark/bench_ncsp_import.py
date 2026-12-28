#!/usr/bin/env python3
"""Compare two trusted Linux neo-node binaries on the same signed NCSP v3.

Run as an ordinary user in a network-isolated environment with loopback.
Supply a package with its adjacent .sig, a 3904-hex public key file and a
JSON array of two recorded getstateroot/getblockhash result pairs. Times
cover fresh MDBX imports with warm inputs. No downloads are performed.
"""
import argparse
import base64
from contextlib import contextmanager
import hashlib
import http.server
import json
import os
from pathlib import Path
import re
import statistics
import subprocess
import sys
import tempfile
import threading
import time


ORDER = "abbabaab"
METHODS = ("getstateroot", "getblockhash")
LABELS = {"a": "baseline", "b": "candidate"}
RPC_HASH = r"0x[0-9a-fA-F]{64}"
TIMEOUT = 1800


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def parse(argv):
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    for arg in ("baseline", "candidate", "package", "operator-key", "rpc-anchors", "work-parent"):
        parser.add_argument("--" + arg, type=lambda x: Path(x).absolute(), required=True)
    parser.add_argument("--network", required=True, choices=("mainnet", "testnet"))
    parser.add_argument("--package-sha256", required=True, metavar="HEX")
    parser.add_argument("--trusted-state-root", required=True, metavar="HEIGHT:ROOT")
    args = parser.parse_args(argv)
    require(re.fullmatch("[0-9a-fA-F]{64}", args.package_sha256), "invalid package SHA-256")
    height, _, root = args.trusted_state_root.partition(":")
    require(re.fullmatch("[0-9]{1,10}", height) and 0 < int(height) < 2**32
            and re.fullmatch(RPC_HASH, root), "expected HEIGHT:0xROOT")
    args.height, args.root = int(height), root.lower()
    require(args.work_parent.is_dir(), "--work-parent must be an existing directory")
    return args


def digest(path):
    value = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            value.update(chunk)
    return value.hexdigest()


def unique_fields(pairs):
    result = dict(pairs)
    require(len(result) == len(pairs), "duplicate field in RPC data")
    return result


def validate_anchors(raw, height, root):
    records = json.loads(raw, object_pairs_hook=unique_fields)
    require(isinstance(records, list) and len(records) == 2, "expected two recorded RPC results")
    hashes = set()
    signed = False
    for entry in records:
        require(isinstance(entry, dict) and set(entry) == set(METHODS), "unexpected RPC result")
        h = entry["getblockhash"]
        require(isinstance(h, str) and re.fullmatch(RPC_HASH, h), "invalid block hash")
        hashes.add(h.lower())
        result = entry["getstateroot"]
        require(isinstance(result, dict) and type(result.get("index")) is int
                and result["index"] == height and isinstance(result.get("roothash"), str)
                and result["roothash"].lower() == root, "recorded height or state root mismatch")
        witnesses = result.get("witnesses", [])
        require(isinstance(witnesses, list) and len(witnesses) <= 1, "invalid root witnesses")
        for witness in witnesses:
            for field in ("invocation", "verification"):
                require(isinstance(witness, dict) and isinstance(witness.get(field), str)
                        and base64.b64decode(witness[field], validate=True), "invalid root witness")
            signed = True
    require(signed and len(hashes) == 1, "missing state-root witness or conflicting block hashes")
    return records


class Reference(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        try:
            size = int(self.headers.get("Content-Length", "0"))
            require(0 < size <= 8192 and self.path in ("/0", "/1"), "invalid request")
            request = json.loads(self.rfile.read(size), object_pairs_hook=unique_fields)
            require(isinstance(request, dict) and request.get("jsonrpc") == "2.0"
                    and type(request.get("id")) is int and request.get("method") in METHODS
                    and request.get("params") == [self.server.height]
                    and type(request["params"][0]) is int, "unexpected RPC method or height")
        except ValueError:
            self.server.reads.append("unexpected")
            self.send_error(400)
            return
        index, method = int(self.path[1:]), request["method"]
        body = json.dumps({"jsonrpc": "2.0", "id": request["id"],
                           "result": self.server.records[index][method]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
        self.server.reads.append(f"{index}/{method}")


@contextmanager
def replay(records, height):
    with http.server.HTTPServer(("127.0.0.1", 0), Reference) as server:
        server.records, server.height, server.reads = records, height, []
        thread = threading.Thread(target=server.serve_forever, args=(0.02,), daemon=True)
        thread.start()
        try:
            yield ",".join(f"http://127.0.0.1:{server.server_port}/{n}" for n in range(2)), server.reads
        finally:
            server.shutdown()
            thread.join()
        expected = [f"{n}/{method}" for n in range(2) for method in METHODS]
        require(sorted(server.reads) == sorted(expected), "incomplete or unexpected dual-anchor RPC reads")


def measure(command, cwd, env, log):
    # RUSAGE_CHILDREN would retain the largest earlier process. Reap just
    # this PID and tell Popen its status so it never waits for the child twice.
    start = time.monotonic()
    with subprocess.Popen(command, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                          stdout=log, stderr=subprocess.STDOUT) as child:
        try:
            while True:
                pid, status, usage = os.wait4(child.pid, os.WNOHANG)
                elapsed = time.monotonic() - start
                if pid:
                    child.returncode = os.WEXITSTATUS(status) if os.WIFEXITED(status) else -os.WTERMSIG(status)
                    return child.returncode, elapsed, usage.ru_maxrss
                require(elapsed < TIMEOUT, "NCSP import timed out")
                time.sleep(0.01)
        finally:
            if child.returncode is None:
                child.kill()


def check_log(log, height):
    log.seek(0)
    found = []
    for raw in log:
        line = re.sub(r"\x1b\[[\d;]*m", "", raw.decode(errors="replace"))
        if "completed verifiable NCSP v3 state snapshot import" in line:
            field = "tip_height"
        elif re.search(r"\bNCSP (?:v3 )?import completed\b.*\bstart_height=\d+\b", line):
            # Older nodes repeat "NCSP v3 import completed" when shutting down.
            field = "final_height"
        else:
            continue
        require(re.findall(rf"\b{field}=(\d+)(?=\s|$)", line) == [str(height)],
                "wrong or missing import height")
        found.append(field)
    require(found == ["tip_height", "final_height"], "missing or duplicate NCSP import completion")


def allocation(storage):
    require((storage / "mdbx.dat").is_file(), "missing MDBX database")
    files = [p.stat().st_blocks * 512 for p in storage.rglob("*") if p.is_file()]
    require(sum(files) > 0, "no allocated storage")
    return len(files), sum(files)


def benchmark(args):
    signature = Path(str(args.package) + ".sig")
    files = {"baseline": args.baseline, "candidate": args.candidate,
             "package": args.package, "signature": signature}
    require(all(p.is_file() for p in [*files.values(), args.operator_key, args.rpc_anchors]),
            "missing binary, package, signature, operator key or RPC recording")
    with args.package.open("rb") as f:
        require(f.read(8) == b"NCSP\x03\0\0\0", "expected an NCSP v3 file")
    with args.operator_key.open("rb") as f:
        key = f.read(3907)
    require(re.fullmatch(rb"[0-9a-fA-F]{3904}(?:\r?\n)?", key), "invalid operator public key")
    key = key.decode("ascii").strip()
    with signature.open("rb") as f:
        require(f.read(1960) == b"NMS1\x01\0\0\0" + bytes.fromhex(key), "wrong signature or operator")
    require(args.rpc_anchors.stat().st_size <= 256 * 1024, "oversized RPC recording")
    raw = args.rpc_anchors.read_bytes()
    anchors = validate_anchors(raw, args.height, args.root)
    hashes = {name: digest(path) for name, path in files.items()}
    require(hashes["package"] == args.package_sha256.lower(), "package SHA-256 mismatch")
    hashes.update(operator_key=hashlib.sha256(bytes.fromhex(key)).hexdigest(),
                  rpc_anchors=hashlib.sha256(raw).hexdigest())
    runs = []
    for i, slot in enumerate(ORDER, 1):
        label = LABELS[slot]
        # Identical warm-up outside every timed interval, including A -> A.
        for name in (label, "signature", "package"):
            require(digest(files[name]) == hashes[name], "benchmark input changed")
        with tempfile.TemporaryDirectory(dir=args.work_parent, prefix="ncsp-ab-") as tmp:
            work = Path(tmp)
            storage = work / "chain"
            storage.mkdir()
            command = [files[label], "--network", args.network, "--backend", "mdbx",
                       "--storage", storage, "--import-ncsp", args.package,
                       "--trusted-state-root", f"{args.height}:{args.root}", "--import-only"]
            with tempfile.TemporaryFile(dir=work) as log:
                with replay(anchors, args.height) as (endpoints, reads):
                    env = dict(HOME=tmp, TMPDIR=tmp, LANG="C.UTF-8", RUST_LOG="info",
                               RAYON_NUM_THREADS="8", TOKIO_WORKER_THREADS="2",
                               NEO_NCSP_ML_DSA_PUBKEY=key, NEO_NCSP_STATE_ROOT_RPC=endpoints)
                    code, elapsed, rss = measure(command, work, env, log)
                    require(code == 0, f"run {i} ({label}) exited with status {code}")
                check_log(log, args.height)
            count, disk = allocation(storage)
            runs.append(dict(run=i, label=label, exit_code=code, elapsed_seconds=elapsed,
                             ru_maxrss_kib=rss, allocated_bytes=disk, file_count=count, anchor_reads=reads))
        print(f"{i}/{len(ORDER)} {label} {elapsed:.3f}s {rss} KiB", file=sys.stderr, flush=True)
    require(all(digest(path) == hashes[name] for name, path in files.items()), "benchmark input changed")
    metrics = ("elapsed_seconds", "ru_maxrss_kib", "allocated_bytes")
    medians = {label: {metric: statistics.median(r[metric] for r in runs if r["label"] == label)
                       for metric in metrics} for label in LABELS.values()}
    return dict(schema="neo-rs.ncsp.import-benchmark.v1", order=ORDER, sha256=hashes,
                network=args.network, height=args.height, state_root=args.root,
                block_hash=anchors[0]["getblockhash"], runs=runs, medians=medians)


def main(argv=None):
    try:
        args = parse(argv)
        require(sys.platform == "linux" and os.geteuid() != 0, "run on Linux as an ordinary user")
        result = benchmark(args)
    except (OSError, ValueError) as exc:
        print(f"NCSP benchmark failed: {exc}", file=sys.stderr)
        return 1
    print(json.dumps(result, separators=(",", ":")))
    return 0


if __name__ == "__main__":
    sys.exit(main())
