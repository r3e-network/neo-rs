import contextlib
import io
import json
import sys
import unittest
from pathlib import Path
from unittest.mock import Mock, patch


ORACLE = Path(__file__).resolve().parents[2] / "tools" / "parity-oracle"
with patch.object(sys, "path", [str(ORACLE), *sys.path]):
    import parity_extended as extended
    import run_3way_check as three
    import run_parity_suite as parity


class ParityRunnerTests(unittest.TestCase):
    def test_standalone_matrix_covers_original_fork_and_distinct_inputs(self):
        class RecordingWorker:
            def __init__(self):
                self.requests = []

            def call(self, req):
                self.requests.append(req)
                return {}

        def emit(cs, rs, failures):
            for gas in [1, 2, 1]:
                req = {"op": "exec_script", "hardfork": "huyao", "script_hex": "40", "gas_limit": gas}
                parity.compare_case("opcodes", "gas", req, cs, rs, failures)

        cs, rs = RecordingWorker(), RecordingWorker()
        with patch.object(parity, "suite_opcodes", emit), patch.object(parity, "suite_syscalls"), \
                patch.object(parity, "suite_natives"):
            count = parity.suite_hardfork_matrix(cs, rs, {}, [])
        self.assertEqual(count, 2 * len(parity.ALL_HARDFORKS))
        self.assertEqual(cs.requests, rs.requests)
        self.assertCountEqual(
            [(req["gas_limit"], req["hardfork"]) for req in cs.requests],
            [(gas, fork) for gas in [1, 2] for fork in parity.ALL_HARDFORKS],
        )

    def test_invalid_suites_and_counts_are_not_successful_empty_runs(self):
        for runner, args in [
            (three, ["--suite", "opcodes,typo"]),
            (three, ["--suite", "fuzz", "--fuzz-count", "0"]),
            (three, ["--samples-per-cluster", "-1"]),
            (three, ["--samples-per-cluster", "0"]),
            (three, ["--samples-per-cluster", "21"]),
            (three, ["--samples-per-cluster", "2.5"]),
            (parity, ["--fuzz-count", "-1"]),
        ]:
            with self.subTest(args=args), patch.object(sys, "argv", ["runner", *args]), \
                    patch.object(parity, "Worker", side_effect=AssertionError("unexpected oracle launch")):
                with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as err:
                    runner.main()
                self.assertEqual(err.exception.code, 2)

    def test_three_way_help_describes_cluster_sampling(self):
        with patch.object(sys, "argv", ["runner", "--help"]), contextlib.redirect_stdout(io.StringIO()) as out:
            with self.assertRaises(SystemExit) as err:
                three.main()
        self.assertEqual(err.exception.code, 0)
        self.assertIn("--samples-per-cluster", out.getvalue())
        self.assertIn("1..20, default 3", " ".join(out.getvalue().split()))

    def test_three_way_sample_limit_is_per_cluster_and_per_run(self):
        def worker(cmd, name):
            replies = {
                "capabilities": {"hardforks": ["huyao"]},
                "native_surface": {"contracts": []},
                "exec_script": {"fee_consumed": int(name == "go-oracle")},
            }
            oracle = Mock()
            oracle.call.side_effect = lambda req: replies[req["op"]]
            return oracle

        def emit(cs, rs, failures):
            for script in ("40", "11"):
                for gas in range(1, 22):
                    cs.call({"op": "exec_script", "script_hex": script, "gas_limit": gas})

        for limit in (1, 7, 20, None):
            args = ["runner", "--suite", "opcodes"]
            if limit is not None:
                args.extend(["--samples-per-cluster", str(limit)])
            with (
                self.subTest(limit=limit), patch.object(sys, "argv", args),
                patch.object(parity, "Worker", side_effect=worker), patch.object(parity, "suite_opcodes", emit),
                patch.dict(parity._NATIVE_HASH_TO_NAME), contextlib.redirect_stdout(io.StringIO()),
                patch.object(Path, "is_file", return_value=True),
                patch.object(parity, "oracle_sha256", return_value="0" * 64),
                patch.object(Path, "write_text") as write,
            ):
                self.assertEqual(three.main(), 0)
                report = json.loads(write.call_args.args[0])
                self.assertEqual(report["counts"]["GO_OUTLIER"], 42)
                self.assertEqual(len(report["clusters"]), 2)
                for cluster in report["clusters"]:
                    self.assertEqual(cluster["count"], 21)
                    retained = [s["req"]["gas_limit"] for s in cluster["samples"]]
                    self.assertEqual(retained, list(range(1, (limit or 3) + 1)))

    def test_unchecked_go_headers_do_not_create_votes_or_hide_mismatches(self):
        # The Go chain is seeded with height zero. Higher headers must get
        # a real verdict, and C# vs Rust must still agree at height zero.
        digest = "0x" + "01" * 32
        base = {"hash": digest, "deserialize_ok": True}
        real = dict(base, verify_ok=False)
        skipped = dict(base, verification_skipped="height_already_present")

        def run(go, rs=real, height=0, include_checked=False):
            def worker(cmd, name):
                responses = {
                    "capabilities": {"hardforks": ["huyao"]},
                    "native_surface": {"contracts": []},
                    "exec_script": {"fee_consumed": 1},
                    "verify_header": {
                        "csharp-oracle": real, "go-oracle": go, "neo-parity-oracle": rs,
                    }[name],
                }
                oracle = Mock()
                oracle.call.side_effect = lambda req: responses[req["op"]]
                return oracle

            def emit(cs, _rs, _failures):
                raw = bytes(84) + height.to_bytes(4, "little") + bytes(24)
                cs.call({"op": "verify_header", "header_hex": raw.hex()})
                if include_checked:
                    cs.call({"op": "exec_script", "script_hex": "40"})

            with (
                patch.object(sys, "argv", ["runner", "--suite", "opcodes"]),
                patch.object(parity, "Worker", side_effect=worker),
                patch.object(parity, "suite_opcodes", emit),
                patch.dict(parity._NATIVE_HASH_TO_NAME), contextlib.redirect_stdout(io.StringIO()),
                patch.object(Path, "is_file", return_value=True),
                patch.object(parity, "oracle_sha256", return_value="0" * 64),
                patch.object(Path, "write_text") as write,
            ):
                code = three.main()
                return code, json.loads(write.call_args.args[0])

        code, report = run(skipped, include_checked=True)
        self.assertEqual(code, 0)
        self.assertEqual(report["counts"]["GO_OUTLIER"], 0)
        self.assertEqual(report["counts"]["ALL_MATCH"], 1)
        self.assertEqual(report["counts"]["go_header_skipped"], 1)
        self.assertEqual(report["counts"]["l3_wire_partitions"], 0)
        self.assertEqual(report["go_header_skips"][0]["hash"], digest)
        self.assertEqual(report["per_suite"]["opcodes"]["go_header_skipped"], 1)
        self.assertNotEqual(run(skipped)[0], 0)  # no comparable requests
        for go, rs, height in [
            (skipped, dict(real, verify_ok=True), 0),
            (skipped, real, 1),
            (dict(skipped, hash="0x" + "02" * 32), real, 0),
            (dict(skipped, verify_ok=True), real, 0),
            (dict(skipped, verification_skipped="unknown"), real, 0),
        ]:
            with self.subTest(go=go, rs=rs, height=height):
                code, report = run(go, rs, height, include_checked=True)
                self.assertNotEqual(code, 0)
                self.assertEqual(report["counts"]["harness_error"], 1)
                self.assertEqual(report["counts"]["go_header_skipped"], 0)
        code, report = run(dict(real, verify_ok=True), height=1)
        self.assertEqual(code, 0)
        self.assertEqual(report["counts"]["GO_OUTLIER"], 1)
        self.assertEqual(report["counts"]["l3_wire_partitions"], 1)

    def test_fee_rejections_require_the_expected_failure_in_each_client(self):
        cases = [
            ("cs", "InvalidOperationException: OnPersist faulted: cannot be negative (Parameter 'amount')"),
            ("go", "onPersist failed: VM has failed: insufficient funds"),
            ("rs", "persist_block 2: Execution error: Total network fee cannot be negative"),
            ("rs", "persist_block_batch: Execution error: Total network fee cannot be negative"),
        ]
        for client, message in cases:
            self.assertTrue(extended.expected_fee_rejection(client, {"harness_error": message}))
            self.assertFalse(extended.expected_fee_rejection(client, {"harness_error": "database unavailable"}))
            self.assertFalse(extended.expected_fee_rejection(client, {}))

    def test_coverage_counts_only_the_expected_final_state(self):
        retired = "PolicyContract.setWhitelistFeeContract"
        data = {
            "any_opcodes": ["ABORT", "ADD"],
            "halt_opcodes": ["ADD", "ABORT"],
            "fault_opcodes": ["ABORTMSG"],
            "any_natives": [retired],
            "halt_natives": [retired],
        }
        summary = extended.dynamic_coverage_summary(data)
        self.assertEqual(summary["opcodes"]["covered"], 2)
        self.assertIn("ABORT", summary["opcodes"]["missing"])
        self.assertIn(retired, summary["natives"]["missing"])
        data["fault_natives"] = [retired]
        self.assertEqual(extended.dynamic_coverage_summary(data)["natives"]["covered"], 1)

    def test_cluster_hint_uses_the_failing_rpc_and_skips_vm_operands(self):
        req = {"op": "rpc_batch", "calls": [{"method": "a"}, {"method": "b"}]}
        self.assertEqual(three.first_script_opcode_hint(req, "$.responses[1].error.code: 1 != 2"), "b")
        self.assertEqual(three.first_script_opcode_hint(req, "$.per_block[1].hash"), "rpc_batch")
        script = parity.ScriptBuilder().push_bytes(bytes([parity.OP["ABORT"]])).op("RET")
        self.assertEqual(three.first_script_opcode_hint({"script_hex": script.to_hex()}), "PUSHDATA1>RET")
        for prefix in ("PUSHDATA1", "PUSHDATA2", "PUSHDATA4"):
            self.assertEqual(list(extended.instruction_offsets(bytes([parity.OP[prefix]]))), [0])

    def test_rpc_cluster_reports_each_differing_call_without_changing_the_first_diff(self):
        req = {"op": "rpc_batch", "calls": [
            {"method": "same"},
            {"method": "getblockhash", "params": [-1]},
            {"method": "invokefunction", "params": ["private argument"]},
        ]}

        def reply(client, code):
            return {"responses": [
                {"error": {"code": -1, "message": client, "data": client}},
                {"error": {"code": code}},
                {"result": {"state": "FAULT", "exception": client}},
            ]}

        raw = (reply("csharp", -32602), reply("go", -109), reply("rust", -32602))
        normalized = tuple(three.normalize_l1(req["op"], r, req) for r in raw)
        bucket, diffs = three.classify_5state(*normalized)
        self.assertEqual(bucket, "THREE_WAY_SPLIT")
        clusters = {}
        for i in range(4):
            three.record_cluster(clusters, bucket, "rpc", f"case_{i}", req, diffs, *raw, normalized=normalized)
        cluster, = clusters.values()
        self.assertEqual((cluster["count"], len(cluster["samples"])), (4, 3))
        self.assertEqual(cluster["diff_path"], "$.responses[*].error.code")
        sample = cluster["samples"][0]
        self.assertEqual(sample["diffs"], diffs)
        self.assertEqual(sample["rpc_call_diffs"], [
            {"index": 1, "method": "getblockhash", "paths": {
                "cs_vs_go": "$.error.code", "rs_vs_go": "$.error.code",
            }},
            {"index": 2, "method": "invokefunction", "paths": {
                "cs_vs_rs": "$.result.exception", "cs_vs_go": "$.result.exception",
                "rs_vs_go": "$.result.exception",
            }},
        ])

    def test_rpc_sample_distinguishes_missing_responses_from_null(self):
        for op in ("state_rpc_batch", "plugins_rpc_batch"):
            with self.subTest(op=op):
                req = {"op": op, "calls": [{"method": "getstateheight"}]}
                raw = ({"responses": []}, {"responses": [None]}, {"responses": [None]})
                bucket, diffs = three.classify_5state(*raw)
                self.assertEqual(bucket, "CS_OUTLIER")
                clusters = {}
                three.record_cluster(clusters, bucket, "rpc", "case", req, diffs, *raw)
                cluster, = clusters.values()
                self.assertEqual(cluster["samples"][0]["rpc_call_diffs"], [
                    {"index": 0, "method": "getstateheight", "paths": {
                        "cs_vs_rs": "$", "cs_vs_go": "$",
                    }},
                ])

    def test_worker_exit_reports_the_operation_and_child_diagnostic(self):
        cmd = [sys.executable, "-c", "import sys; print('missing dependency', file=sys.stderr)"]
        worker = parity.Worker(cmd, "probe")
        self.addCleanup(worker.close)
        worker.proc.wait(timeout=10)
        with self.assertRaisesRegex(RuntimeError, r"(?s)probe.*capabilities.*missing dependency"):
            worker.call({"op": "capabilities"})

    def test_cross_verification_compares_values_including_empty_storage(self):
        class Verifier:
            def call(self, req):
                token = req["calls"][0]["params"][1]
                return {"responses": [{"result": "" if token == "first" else "Yw=="}]}

        params = ["root", "contract", "key"]
        req = {"calls": [{"method": method, "params": params} for method in ["getstate", "getproof", "findstates"]]}
        producer = {"responses": [
            {"result": "YQ=="}, {"result": "single"},
            {"result": {"firstProof": "first", "lastProof": "last", "results": [{"value": ""}, {"value": "Yg=="}]}},
        ]}
        issues = three.cross_verify_merkle_proofs(Verifier(), Verifier(), Verifier(), req, producer, {}, {})
        self.assertCountEqual(
            [(item["direction"], item["method"]) for item in issues],
            [(direction, method) for direction in ("cs->go", "cs->rs") for method in ("getproof", "findstates")],
        )
