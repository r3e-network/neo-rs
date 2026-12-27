"""Offline checks for the fixed-input timing harness. No oracle binaries required."""

import base64
import io
import json
import sys
import tempfile
import unittest
from collections import Counter
from pathlib import Path
from unittest.mock import patch

import run_perf_matrix as perf


def probe_reply(request):
    if request["op"] == "native_surface":
        return {"contracts": [
            {"name": name, "hash": value} for name, value in {
                "GasToken": "0xd2a4cff31913016155e38e474a2c06d08be276cf",
                "ContractManagement": "0xfffdc93764dbaddd97c48f252a53ea4643faa3fd",
                "StdLib": "0xacce6fd80d44e1796aa0c2c625e9e4e0ce39efc0",
            }.items()
        ]}
    roots = [
        "0x" + "00" * 32,  # the performance calls do not use the genesis root
        "0xedbc10cc0a3638731f2c4fc30021ce185b0629ba6d988947f0a198ad36bb6d45",
        "0xfc990b75f9ae84b8335ab3257dbdc33180eb149693898a79a36f1c3dc5fcb3fe",
    ]
    return {"responses": [{"result": {"roothash": root}} for root in roots]}


class PerfMatrixTests(unittest.TestCase):
    def test_original_requests_including_the_state_probe(self):
        cases = list(perf.workloads(probe_reply))
        self.assertEqual([c[0] for c in cases], list(perf.INPUT_SHA256))
        self.assertEqual([c[2] for c in cases], [2048, 512, 6144, 4096, 1024, 250000, 1000])
        for name, _, _, request in cases:
            with self.subTest(name=name):
                self.assertEqual(perf.digest(perf.encode(request)), perf.INPUT_SHA256[name])

    def test_changed_workload_never_reaches_reference(self):
        changed = [("empty", "blocks", 0, perf.state([]))]
        with patch.object(perf, "workloads", return_value=changed):
            with self.assertRaisesRegex(ValueError, "unexpected input SHA-256"):
                perf.prepare(lambda _: self.fail("sent a different workload"))

    def test_invalid_reference_cannot_be_a_baseline(self):
        root = {"index": 0, "state_root": "f" * 64}
        for request, response in (
            (perf.vm(""), {"vm_state": "FAULT"}),
            (perf.state([]), {"per_block": [], "responses": []}),
            (perf.state([]), {"per_block": [root]}),
            (perf.state([]), {"per_block": [dict(root, state_root="0" * 64)], "responses": []}),
            (perf.state([]), {"per_block": [dict(root, state_root="f")], "responses": []}),
            (perf.state([], [{}]), {"per_block": [root], "responses": [{"error": {"code": -1}}]}),
        ):
            with self.assertRaisesRegex(ValueError, "invalid C# reference"):
                perf.validate_reference("case", request, response)

    def test_cli_check_only_preserves_existing_report(self):
        local = Path(__file__).resolve()
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "results" / "check.json"
            cli = [
                "matrix", "--csharp-dll", str(local), "--report", str(dest),
                "--check-only", f"A={local}", f"B={local}",
            ]
            with patch.object(sys, "argv", cli), patch.object(perf, "run", return_value={"ok": True}) as run:
                perf.main()
                run.assert_called_once_with(local, {"A": local, "B": local}, 0, 0)
                with patch.object(sys, "stderr", io.StringIO()), self.assertRaises(SystemExit):
                    perf.main()
                self.assertEqual(run.call_count, 1)
                self.assertEqual(json.loads(dest.read_bytes()), {"ok": True})

    def test_balanced_positions_without_factorial_growth(self):
        with self.assertRaises(ValueError):
            perf.balanced_orders(["only"])
        for n in (2, 3, 4, 8):
            labels = list(range(n))
            orders = perf.balanced_orders(labels)
            self.assertEqual(len(orders), 2 if n == 2 else 2 * n)
            for order in orders:
                self.assertCountEqual(order, labels)
            for column in zip(*orders):
                self.assertEqual(Counter(column), Counter(labels * (len(orders) // n)))

    def test_same_wire_and_only_measure_balanced_rounds(self):
        events = []
        wire = b'{"op":"mock"}\n'

        def stub(label):
            def call(payload):
                self.assertIs(payload, wire)
                events.append(label)
                return b'{"ok":true}'
            return call

        workers = {name: stub(name) for name in "AB"}
        orders = perf.balanced_orders(workers) * 2
        ticks = [n for ms in range(1, 9) for n in (0, ms * 1_000_000)]
        with patch.object(perf.time, "perf_counter_ns", side_effect=ticks):
            results = perf.benchmark("case", wire, {"ok": True}, workers, 9, 3, orders)
        self.assertEqual("".join(events), "AB" + "AAABBB" + "ABBAABBA")
        self.assertEqual(results["A"]["samples_ms"], [1, 4, 5, 8])
        self.assertEqual(results["B"]["samples_ms"], [2, 3, 6, 7])
        self.assertEqual(results["A"]["quartiles_ms"], [3.25, 4.5, 5.75])
        self.assertEqual(results["A"]["median_ms"], 4.5)
        self.assertEqual(results["A"]["median_per_sec"], 2000)

    def test_fail_on_initial_warmup_or_timed_drift(self):
        for fail_at in range(3):
            # JSON booleans must not compare equal to numeric one.
            replies = iter([b'{"n":1}'] * fail_at + [b'{"n":true}'])
            with self.assertRaisesRegex(ValueError, "case/A disagrees"):
                perf.benchmark(
                    "case", b"", {"n": 1}, {"A": lambda _: next(replies)}, 1, 1, [("A",)]
                )

    def test_check_only_accepts_proof_order_but_rejects_changed_nodes(self):
        def proof(nodes):
            wire = b"\x01k\x02" + b"".join(b"\x01" + node for node in nodes)
            return perf.encode({"responses": [{"result": base64.b64encode(wire).decode()}]})

        expected = perf.normalize("proof", json.loads(proof([b"a", b"b"])))
        workers = {"A": lambda _: proof([b"b", b"a"])}
        with patch.object(perf.time, "perf_counter_ns", side_effect=AssertionError):
            result = perf.benchmark("proof", b"", expected, workers, 1, 0, [])
        self.assertEqual(result["A"]["samples_ms"], [])
        self.assertNotIn("median_ms", result["A"])
        workers["A"] = lambda _: proof([b"a", b"c"])
        with self.assertRaisesRegex(ValueError, "proof/A disagrees"):
            perf.benchmark("proof", b"", expected, workers, 1, 0, [])


if __name__ == "__main__":
    unittest.main()
