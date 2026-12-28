"""Offline coverage of the workspace audit and profiling entry points."""

import contextlib
import importlib.util
import io
import json
import os
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path
from unittest.mock import patch

try:
    import tomllib
except ImportError:
    tomllib = None

SCRIPTS = Path(__file__).resolve().parents[1]
ROOT = SCRIPTS.parent
SPEC = importlib.util.spec_from_file_location("divergence", SCRIPTS / "find-stateroot-divergence.py")
finder = importlib.util.module_from_spec(SPEC)
with patch.object(sys, "path", [str(SCRIPTS), *sys.path]):
    SPEC.loader.exec_module(finder)


@unittest.skipUnless(tomllib, "manifest checks require Python 3.11")
class CargoEntrypoints(unittest.TestCase):
    def test_mainnet_workflow_selects_json_processor(self):
        manifest = ROOT / "tools/state-root-diff/Cargo.toml"
        package = tomllib.loads(manifest.read_text(encoding="utf-8"))
        binary = next(b["name"] for b in package["bin"] if b["path"] == "rust_state_processor.rs")
        workflow = (ROOT / ".github/workflows/mainnet-validation.yml").read_text(encoding="utf-8")
        command = next(line for line in workflow.splitlines() if "cargo run " in line)
        self.assertIn(f"-p {package['package']['name']} --bin {binary} --", command)

    def test_profiling_targets_declared_benchmark(self):
        package = tomllib.loads((ROOT / "benches-package/Cargo.toml").read_text(encoding="utf-8"))
        name = next(b["name"] for b in package["bench"] if b.get("path") == "benches/block_processing.rs")
        script = (SCRIPTS / "profiling/benchmark.sh").read_text(encoding="utf-8")
        command = next(line for line in script.splitlines() if "cargo bench " in line)
        self.assertIn(f"-p {package['package']['name']} --bench {name}", command)
        self.assertNotIn("--profile-time", command)


class MainnetInputs(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        directory = Path(temp.name)
        self.checkout = directory / "checkout"
        self.checkout.mkdir()
        self.blocks = directory / "blocks.json"
        self.roots = directory / "roots.json"
        self.packet = {"network": "mainnet", "start_height": 0, "end_height": 0, "block_count": 1,
                       "blocks": [{"height": 0, "hash": "0x" + "ab" * 32}]}
        self.genesis = {"height": 0, "block_hash": self.packet["blocks"][0]["hash"],
                        "state_root_hash": "0x" + "cd" * 32}
        self.blocks.write_text(json.dumps(self.packet), encoding="utf-8")
        self.roots.write_text(json.dumps({"state_roots": [self.genesis]}), encoding="utf-8")
        workflow = (ROOT / ".github/workflows/mainnet-validation.yml").read_text(encoding="utf-8")
        self.code = textwrap.dedent(workflow.split("python3 - <<'PY'\n", 1)[1].split("\n          PY", 1)[0])

    def validate(self, **overrides):
        env = {"GITHUB_WORKSPACE": str(self.checkout), "BLOCKS_FILE": str(self.blocks),
               "CSHARP_STATE_ROOTS": str(self.roots), "EXPECTED_END_HEIGHT": "0"}
        with patch.dict(os.environ, dict(env, **overrides)):
            # Only the workflow's Python preflight. No checkout, build or replay.
            exec(self.code, {})

    def test_workflow_requires_external_absolute_files(self):
        self.validate()
        for key, source in (("BLOCKS_FILE", self.blocks), ("CSHARP_STATE_ROOTS", self.roots)):
            inside = self.checkout / source.name
            inside.write_bytes(source.read_bytes())
            for path in (str(inside), source.name):
                with self.subTest(key=key, path=path), self.assertRaisesRegex(SystemExit, "outside|absolute"):
                    self.validate(**{key: path})

    def test_workflow_demands_unique_integer_heights(self):
        for value in (False, 0.0):
            self.packet["blocks"][0]["height"] = value
            self.blocks.write_text(json.dumps(self.packet), encoding="utf-8")
            with self.subTest(block=value), self.assertRaises(SystemExit):
                self.validate()
        self.packet["blocks"][0]["height"] = 0
        self.blocks.write_text(json.dumps(self.packet), encoding="utf-8")
        for heights in ([0, 0], [False], [0.0]):
            rows = [dict(self.genesis, height=h) for h in heights]
            self.roots.write_text(json.dumps({"state_roots": rows}), encoding="utf-8")
            with self.subTest(heights=heights), self.assertRaises(SystemExit):
                self.validate()
        self.roots.write_text(json.dumps({"state_roots": [self.genesis, dict(self.genesis, height=1)]}))
        self.validate()  # A longer, unique reference archive is allowed.
        self.roots.write_text('{"state_roots":[{"height":1,"height":0,"block_hash":"'
                              + self.genesis["block_hash"] + '"}]}')
        with self.assertRaisesRegex(SystemExit, "duplicate"):
            self.validate()


class ReadOnlyDivergence(unittest.TestCase):
    def invoke(self, reply, *args, previous=None):
        with tempfile.TemporaryDirectory() as tmp, contextlib.redirect_stdout(io.StringIO()) as output:
            argv = ["find", "--repo-dir", tmp, *args]
            report = Path(tmp) / "divergence_result.json"
            if previous is not None:
                report.write_text(json.dumps(previous))
            with patch.object(sys, "argv", argv), patch.object(finder, "rpc_call", side_effect=reply), \
                    patch("time.sleep"), patch("subprocess.Popen", side_effect=AssertionError("node launch")):
                try:
                    finder.main()
                    status = 0
                except SystemExit as exc:
                    status = exc.code
            return status, output.getvalue(), json.loads(report.read_text()) if report.exists() else None

    def test_unavailable_local_rpc_never_launches_node(self):
        with patch("os.path.isfile", return_value=True):
            status, output, report = self.invoke(lambda *_: (None, "offline"))
        self.assertEqual(status, 1)
        self.assertIn("127.0.0.1:10332", output)
        self.assertIn("--local", output)
        self.assertIsNone(report)

    def test_existing_node_comparison_and_legacy_flags(self):
        def reply(url, method, params):
            if method == "getblockcount":
                return 9, None
            self.assertEqual(method, "getstateroot")
            height, = params
            differs = url == finder.REFERENCE_RPC and height >= 3
            return {"index": height, "roothash": "0x" + ("ab" if differs else "cd") * 32}, None

        status, _, report = self.invoke(reply, "--no-start-node", "--max-height", "8")
        self.assertEqual(status, 0)
        self.assertEqual(report["first_divergent_block"], 3)
        self.assertEqual(report["max_height_searched"], 8)

    def test_unavailable_custom_reference_is_not_a_divergence(self):
        reference = "https://reference.invalid/rpc"

        def reply(url, method, params):
            self.assertIn(url, (finder.LOCAL_RPC, reference))
            if method == "getblockcount":
                return 3, None
            height, = params
            if url == reference and height == 2:
                return None, "offline"
            return {"index": height, "roothash": "0x" + "ab" * 32}, None

        status, _, report = self.invoke(reply, "--reference", reference)
        self.assertEqual(status, 1)
        self.assertIsNone(report)

    def test_unavailable_midpoint_cannot_prove_a_boundary(self):
        calls = 0

        def reply(url, method, params):
            nonlocal calls
            calls += 1
            self.assertLess(calls, 30, "binary search kept revisiting the same interval")
            if method == "getblockcount":
                return 5, None
            height, = params
            if url == finder.LOCAL_RPC and height == 3:
                return None, "not available"
            differs = url == finder.REFERENCE_RPC and height == 4
            return {"index": height, "roothash": "0x" + ("ab" if differs else "cd") * 32}, None

        status, _, report = self.invoke(reply)
        self.assertEqual(status, 1)
        self.assertIsNone(report)

    def test_https_route_preserves_query(self):
        with patch("http.client.HTTPSConnection") as https, patch("http.client.HTTPConnection") as http:
            client = https.return_value
            client.getresponse.return_value.status = 200
            client.getresponse.return_value.read.return_value = b'{"jsonrpc":"2.0","id":1,"result":42}'
            result, _ = finder.rpc_call("https://reference.invalid/path/rpc?chain=n3", "getblockcount")
            http.assert_not_called()
            self.assertEqual(result, 42)
            self.assertEqual(client.request.call_args.args[:2], ("POST", "/path/rpc?chain=n3"))

    def test_default_uses_current_tip_and_records_only_checked_heights(self):
        local = "http://127.0.0.1:10332/api?key=example-private"
        reference = "https://ref.invalid/rpc?key=example-reference"
        tip = 400_001

        def reply(url, method, params):
            self.assertIn(url, (local, reference))
            if method == "getblockcount":
                return tip + 1, None
            height, = params
            return {"index": height, "roothash": "0x" + "ab" * 32}, None

        status, text, report = self.invoke(reply, "--local", local, "--reference", reference,
                                           previous={"first_divergent_block": 17})
        self.assertEqual(status, 0)
        self.assertIsNone(report["first_divergent_block"])
        self.assertEqual(report["sampled_heights"], [0, tip])
        self.assertEqual(report["max_height_searched"], tip)
        self.assertNotIn("example-", text + json.dumps(report))
        self.assertIn("sample", report["note"].lower())

    def test_each_observation_binds_to_its_original_request(self):
        for tip, first in ((0, 0), (0, None), (8, 0), (8, 1), (8, 7), (8, 8)):
            seen = set()

            def reply(url, method, params):
                if method == "getblockcount":
                    return tip + 1, None
                height, = params
                self.assertLessEqual(height, tip)
                self.assertNotIn((url, height), seen)
                seen.add((url, height))
                differs = url == finder.REFERENCE_RPC and first is not None and height >= first
                return {"index": height, "rootHash": ("AB" if differs else "CD") * 32}, None

            with self.subTest(tip=tip, first=first):
                status, _, report = self.invoke(reply, "--max-height", "20")
                self.assertEqual(status, 0)
                self.assertEqual(report["first_divergent_block"], first)
                self.assertEqual(report["requested_max_height"], 20)
                self.assertEqual(report["max_height_searched"], tip)
                self.assertEqual(report["sampled_heights"], [r["block"] for r in report["details"]])
                self.assertEqual(len(seen), 2 * len(report["details"]))

    def test_contradictory_samples_do_not_publish_a_boundary(self):
        def reply(url, method, params):
            if method == "getblockcount":
                return 6, None
            height, = params
            differs = url == finder.REFERENCE_RPC and height in (1, 5)
            return {"index": height, "roothash": ("AB" if differs else "CD") * 32}, None

        status, _, report = self.invoke(reply)
        self.assertEqual(status, 1)
        self.assertIsNone(report)

    def test_report_records_the_reference_that_actually_answered(self):
        def reply(url, method, params):
            if method == "getblockcount":
                return 1, None
            if url == finder.REFERENCE_RPC:
                return None, "offline"
            return {"index": 0, "roothash": "ab" * 32}, None

        status, _, report = self.invoke(reply)
        self.assertEqual(status, 0)
        self.assertEqual(report["details"][0]["reference_endpoint"], finder.FALLBACK_SEEDS[0])
        status, _, report = self.invoke(reply, "--reference", finder.REFERENCE_RPC)
        self.assertEqual(status, 1)
        self.assertIsNone(report)

    def test_missing_requested_height_does_not_replace_previous_report(self):
        previous = {"first_divergent_block": 17}

        def reply(url, method, params):
            if method == "getblockcount":
                return 5, None
            height, = params
            if height == 3 and url == finder.LOCAL_RPC:
                return None, "missing"
            return {"index": height, "roothash": "0x" + "ab" * 32}, None

        status, _, report = self.invoke(reply, "--max-height", "3", previous=previous)
        self.assertEqual(status, 1)
        self.assertEqual(report, previous)

    def test_divergence_rejects_bad_roots_and_conflicting_aliases(self):
        root = "0x" + "ab" * 32
        valid = {"index": 0, "roothash": root}
        for obj, err in [(dict(valid, index=1), None), (dict(valid, index=False), None),
                         (dict(valid, rootHash="cd" * 32), None), (dict(valid, roothash="abc"), None),
                         ({"index": 0}, None), (valid, {}), (valid, "RPC error")]:
            with self.subTest(obj=obj, err=err), patch.object(finder, "rpc_call", return_value=(obj, err)):
                self.assertIsNone(finder.get_stateroot("local", 0, retries=1))
        for obj in ({"index": 0, "rootHash": root.upper()}, dict(valid, rootHash=root[2:].upper())):
            with patch.object(finder, "rpc_call", return_value=(obj, None)):
                self.assertEqual(finder.get_stateroot("local", 0, retries=1), root)


if __name__ == "__main__":
    unittest.main()
