"""Compare local neo-parity-oracle builds on fixed Huyao inputs checked against C#."""

from __future__ import annotations

import argparse
import hashlib
import itertools
import json
import os
import platform
import re
import statistics
import struct
import subprocess
import time
from contextlib import ExitStack, contextmanager
from pathlib import Path

import parity_extended
import parity_state
import run_parity_suite as parity

# SHA-256 over compact, key-sorted JSON, excluding the line terminator. Refuse
# a silent workload change if a shared parity fixture or its reference changes.
INPUT_SHA256 = {
    "empty": "6aaaf02a169b1574a527b9764885d90aaf805f328093a1f9ae3e90b159b88bf9",
    "gas_1": "63573e5a3330ce7fa585d63d8d54f1da583ca139f145a4cab565cb329e9560b4",
    "gas_64": "8ad3115b25019c25ed591a5ee2c221d679591c343953d8dd8934b66060234157",
    "getstate": "9d8e6697ffff2d7b96271fbd1f9cfce1b508b72a3cc373c629a9c36d9e023638",
    "proof": "d5553853e07ba6fe4db935880b3bcbd17ab7c19305555a89bcff4d1000e3513c",
    "loop": "a27a7ad087d8e1d98170a29c7ec0c06b560632831ccbb161f4a3c9740fbebb9d",
    "native": "f27cb99388b3f2e06f6e9b414ade438cfe378cc291af0dea914963967b98a29e",
}


def encode(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":")).encode()


def digest(data):
    return hashlib.sha256(data).hexdigest()


def state(blocks, calls=()):
    return dict(op="state_rpc_batch", hardfork="huyao", blocks=blocks, calls=list(calls))


def frame(height, txs):
    return dict(timestamp=1_700_000_000_000 + 15_000 * height, txs=txs)


def vm(script):
    return dict(op="exec_script", hardfork="huyao", script_hex=script, gas_limit=10**12)


def integer_loop(count):
    sb = parity.ScriptBuilder().op("INITSLOT", b"\x02\x00")
    sb.op("PUSH0").op("STLOC0").op("PUSH0").op("STLOC1")
    start = len(sb.buf)
    sb.op("LDLOC0").push_int(count)
    guard = len(sb.buf)
    sb.op("JMPGE_L", bytes(4))
    for op in ("LDLOC1", "LDLOC0", "ADD", "STLOC1", "LDLOC0", "INC", "STLOC0"):
        sb.op(op)
    sb.op("JMP_L", struct.pack("<i", start - len(sb.buf)))
    struct.pack_into("<i", sb.buf, guard + 1, len(sb.buf) - guard)
    return vm(sb.op("LDLOC1").op("RET").to_hex())


def state_probe(query, hashes):
    # Reuse the state suite's deterministic deployment, mutation and root lookup.
    # Stop before submitting its mixed batch of positive and negative RPC cases.
    class Prepared(Exception):
        pass

    class Capture:
        def call(self, request):
            if any(c["method"] == "getstate" for c in request["calls"]):
                raise Prepared(request)
            return query(request)

    try:
        parity_state.suite_state_rpc(parity._extended_api(), Capture(), None, hashes, [])
    except Prepared as ready:
        return ready.args[0]
    raise RuntimeError("state suite did not construct its StateProbe request")


def workloads(query):
    contracts = query({"op": "native_surface", "hardfork": "huyao"})["contracts"]
    hashes = {c["name"]: parity.uint160_from_hex_display(c["hash"]) for c in contracts}
    sb = parity.ScriptBuilder
    sender, _ = parity_extended.bft_and_committee_accounts(sb, parity.hash160)
    transfer = sb().call_contract(hashes["GasToken"], "transfer", parity.CALL_ALL, [
        lambda b: b.push_bytes(sender), lambda b: b.push_bytes(b"\x42" * 20),
        lambda b: b.push_int(1), lambda b: b.op("PUSHNULL"),
    ]).op("ASSERT").to_bytes()
    yield "empty", "blocks", 2048, state([frame(i, []) for i in range(1, 2049)])
    for count, heights in ((1, 512), (64, 96)):
        blocks = []
        for height in range(1, heights + 1):
            txs = [
                parity.build_app_tx_bytes(
                    sender, transfer, sys_fee=50_000_000, net_fee=0,
                    valid_until=10_000, nonce=height * 100 + k,
                ).hex()
                for k in range(count)
            ]
            blocks.append(frame(height, txs))
        yield f"gas_{count}", "transactions", count * heights, state(blocks)

    probe = state_probe(query, hashes)
    # k2 before and after mutation, k3 before deletion and k6 after insertion.
    calls = probe["calls"]
    reads = [calls[i] for i in (5, 6, 7, 10)]
    proofs = [c for c in calls if c["method"] == "getproof"][:2]
    yield "getstate", "calls", 4096, state(probe["blocks"], reads * 1024)
    yield "proof", "calls", 1024, state(probe["blocks"], proofs * 512)
    yield "loop", "iterations", 250_000, integer_loop(250_000)
    native = sb().call_contract(
        hashes["StdLib"], "serialize", parity.CALL_ALL, [lambda b: b.push_bytes(b"neo-rs")]
    ).op("DROP")
    yield "native", "calls", 1000, vm(native.to_hex() * 1000 + sb().op("RET").to_hex())


@contextmanager
def worker(label, command):
    # Use binary pipes for both implementations so Windows sends the exact same
    # bytes. Inherit stderr to avoid a full, unread diagnostic pipe.
    with subprocess.Popen(
        command, cwd=parity.ROOT, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        env=os.environ | {"DOTNET_CLI_TELEMETRY_OPTOUT": "1"},
    ) as proc:
        def call(wire):
            proc.stdin.write(wire)
            proc.stdin.flush()
            for line in proc.stdout:
                if line.startswith(b"@PARITY@"):
                    return line[8:].rstrip(b"\r\n")
            raise RuntimeError(f"{label} exited without a response ({proc.poll()})")

        try:
            yield call
        finally:
            try:
                proc.stdin.close()
                proc.wait(timeout=10)
            except (OSError, subprocess.TimeoutExpired):
                proc.kill()
                proc.wait()
        if proc.returncode:
            raise RuntimeError(f"{label} exited with status {proc.returncode}")


def validate_reference(name, request, response):
    if request["op"] == "exec_script":
        valid = response.get("vm_state") == "HALT" and response.get("fault") is None
    else:
        blocks, replies = response.get("per_block"), response.get("responses")
        valid = (
            isinstance(blocks, list) and isinstance(replies, list)
            and len(blocks) == len(request["blocks"]) + 1
            and all(
                b.get("index") == i and re.fullmatch("[0-9a-fA-F]{64}", b.get("state_root", ""))
                and b["state_root"] != "0" * 64
                for i, b in enumerate(blocks)
            )
            and len(replies) == len(request["calls"])
            and all("error" not in r and r.get("result") is not None for r in replies)
        )
    if not valid or "error" in response or "harness_error" in response:
        raise ValueError(f"{name}: invalid C# reference")


def normalize(name, response):
    if name == "proof":
        for reply in response["responses"]:
            reply["result"] = parity_state._canonicalize_proof_b64(reply["result"])
    return response


def prepare(reference):
    def query(request):
        return json.loads(reference(encode(request) + b"\n"))

    cases, details = {}, {}
    for name, unit, work, request in workloads(query):
        body = encode(request)
        sha = digest(body)
        if sha != INPUT_SHA256[name]:
            raise ValueError(f"{name}: unexpected input SHA-256 {sha}")
        wire = body + b"\n"
        print(f"Checking the C# reference for {name}", flush=True)
        response = json.loads(reference(wire))
        validate_reference(name, request, response)
        details[name] = dict(
            unit=unit, work=work, input_sha256=sha, output_sha256=digest(encode(response))
        )
        expected = normalize(name, response)
        details[name]["normalized_output_sha256"] = digest(encode(expected))
        cases[name] = wire, expected
    if cases.keys() != INPUT_SHA256.keys():
        raise ValueError("incomplete benchmark inputs")
    return cases, details


def balanced_orders(labels):
    labels = tuple(labels)
    if len(labels) < 2:
        raise ValueError("specify at least two builds")
    if len(labels) <= 3:
        return list(itertools.permutations(labels))
    # Avoid factorial growth. Each build occupies every position twice.
    rotations = [labels[i:] + labels[:i] for i in range(len(labels))]
    return rotations + [order[::-1] for order in rotations]


def benchmark(name, wire, expected, workers, work, warmup, orders):
    results, first = {}, {}

    def check(label, raw):
        if first.get(label) != raw:
            diff = parity.first_diff(expected, normalize(name, json.loads(raw)))
            if diff:
                raise ValueError(f"{name}/{label} disagrees with C#: {diff[:300]}")

    for label, call in workers.items():
        raw = call(wire)
        check(label, raw)
        first[label] = raw
        results[label] = dict(response=digest(raw), samples_ms=[])
    for label, call in workers.items():
        for _ in range(warmup):
            check(label, call(wire))
    for order in orders:
        for label in order:
            call = workers[label]
            start = time.perf_counter_ns()
            raw = call(wire)
            elapsed = (time.perf_counter_ns() - start) / 1e6
            check(label, raw)
            results[label]["samples_ms"].append(elapsed)
    for result in results.values():
        samples = result["samples_ms"]
        if samples:
            median = statistics.median(samples)
            result.update(
                median_ms=median,
                quartiles_ms=statistics.quantiles(samples, n=4, method="inclusive"),
                median_per_sec=work * 1000 / median,
            )
    return results


def run(dll, builds, warmup, repetitions):
    orders = balanced_orders(builds) * repetitions
    report = dict(
        platform=platform.platform(), cpu=os.environ.get("PROCESSOR_IDENTIFIER"),
        python=platform.python_version(), csharp_dll_sha256=digest(dll.read_bytes()),
        binaries={name: digest(path.read_bytes()) for name, path in builds.items()},
        timing="milliseconds including request and response pipes, excludes Python JSON decoding",
        warmup=warmup, repetitions=repetitions, orders=orders, results={},
    )
    with worker("C#", ["dotnet", str(dll)]) as reference:
        cases, report["input"] = prepare(reference)

    with ExitStack() as stack:
        workers = {
            label: stack.enter_context(worker(label, [str(path)]))
            for label, path in builds.items()
        }
        for name, (wire, expected) in cases.items():
            result = benchmark(
                name, wire, expected, workers, report["input"][name]["work"], warmup, orders
            )
            report["results"][name] = result
            print(f"{name} matched C# on {', '.join(builds)}", flush=True)
            for label, row in result.items():
                if row["samples_ms"]:
                    print(label, "ms (p25,p50,p75)", *(f"{q:.3f}" for q in row["quartiles_ms"]))
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--csharp-dll", type=Path, required=True)
    parser.add_argument("--report", type=Path, required=True, help="new JSON output file")
    parser.add_argument("--check-only", action="store_true", help="compare once without timing")
    parser.add_argument("--warmup", type=int, default=3, help="untimed calls after parity check")
    parser.add_argument("--repetitions", type=int, default=2, help="cycles of balanced orders")
    parser.add_argument("builds", nargs="+", metavar="LABEL=EXE")
    args = parser.parse_args()
    if args.warmup < 1 or args.repetitions < 1:
        parser.error("--warmup and --repetitions must be positive")
    if not args.csharp_dll.is_file():
        parser.error("--csharp-dll must be a local file")
    if args.report.exists():
        parser.error("choose a new --report file")
    builds = {}
    for entry in args.builds:
        label, _, path = entry.partition("=")
        if not label.strip() or label in builds or not Path(path).is_file():
            parser.error(f"expected a unique LABEL=EXE with a local executable, got {entry!r}")
        builds[label] = Path(path).resolve()
    if len(builds) < 2:
        parser.error("specify at least two builds")
    warmup, repetitions = (0, 0) if args.check_only else (args.warmup, args.repetitions)
    args.report.parent.mkdir(parents=True, exist_ok=True)
    report = run(args.csharp_dll.resolve(), builds, warmup, repetitions)
    with args.report.open("x", encoding="utf-8") as output:
        json.dump(report, output, indent=2)
        output.write("\n")


if __name__ == "__main__":
    main()
