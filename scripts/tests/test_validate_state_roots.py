"""Exercise the bounded state-root command with in-memory RPC replies."""

import contextlib
import importlib.util
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

SCRIPTS = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("validate_state_roots", SCRIPTS / "validate-state-roots.py")
validator = importlib.util.module_from_spec(SPEC)
with patch.object(sys, "path", [str(SCRIPTS), *sys.path]):
    SPEC.loader.exec_module(validator)

ROOT = "0x" + "ab" * 32
OTHER = "0x" + "cd" * 32


class StateRootRange(unittest.TestCase):
    def compare(self, end, override, expected, local="local", reference="ref"):
        def reply(url, method, params=None, timeout=None):
            if method == "getblockcount":
                return end + 1, None
            if method == "getstateheight":
                return {"localrootindex": end}, None
            self.assertEqual(method, "getstateroot")
            height, = params
            return override.get((url, height), ({"index": height, "roothash": ROOT}, None))

        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "summary.json"
            argv = ["validate", "--local", local, "--reference", reference, "--end", str(end),
                    "--batch", "2", "--output", str(out)]
            output = io.StringIO()
            with patch.object(sys, "argv", argv), patch.object(validator, "rpc_call", side_effect=reply), \
                    contextlib.redirect_stdout(output), self.assertRaises(SystemExit) as exit_status:
                validator.main()
            report = json.loads(out.read_text(encoding="utf-8"))
            self.assertEqual(exit_status.exception.code, expected)
            self.assertEqual(report["result"], "FAIL" if expected else "PASS")
            self.assertIn("Result:           " + report["result"], output.getvalue())
            self.assertNotIn("qa-query-value", output.getvalue() + json.dumps(report))
            self.assertEqual(report["total_compared"] + report["errors"], end + 1)
            return report

    def test_inclusive_end_and_multiple_batches(self):
        self.assertEqual(self.compare(0, {}, 0)["total_matched"], 1)
        self.assertEqual(self.compare(2, {}, 0)["total_matched"], 3)
        result = self.compare(2, {("ref", 2): ({"index": 2, "roothash": OTHER}, None)}, 1)
        self.assertEqual(result["total_mismatched"], 1)

    def test_unavailable_root_is_not_a_match(self):
        for endpoint in ("ref", "local"):
            for end in (0, 2):
                with self.subTest(endpoint=endpoint, end=end):
                    report = self.compare(end, {(endpoint, end): (None, "unavailable")}, 1)
                    self.assertEqual(report["errors"], 1)
                    self.assertEqual(report["total_matched"], end)

    def test_root_belongs_to_requested_height(self):
        for value in ({"index": 1, "roothash": ROOT}, {"index": False, "roothash": ROOT},
                      {"index": 0, "roothash": ROOT, "rootHash": OTHER},
                      {"index": 0, "roothash": "missing"}):
            with self.subTest(value=value):
                replies = {(url, 0): (value, None) for url in ("ref", "local")}
                self.assertEqual(self.compare(0, replies, 1)["errors"], 1)
        self.compare(0, {("ref", 0): ({"index": 0, "rootHash": ROOT.upper()}, None)}, 0)

    def test_matching_aliases_and_error_responses(self):
        value = {"index": 0, "roothash": ROOT, "rootHash": ROOT[2:].upper()}
        self.compare(0, {("ref", 0): (value, None)}, 0)
        for err in ({}, "", {"code": -32603}):
            with self.subTest(error=err):
                self.assertEqual(self.compare(0, {("local", 0): (value, err)}, 1)["errors"], 1)

    def test_query_values_and_rpc_error_text_stay_out_of_evidence(self):
        left = "http://localhost:10332/rpc?key=qa-query-value-1"
        right = "http://localhost:10332/rpc?key=qa-query-value-2"
        report = self.compare(0, {(left, 0): (None, f"request failed at {left}")}, 1, left, right)
        self.assertNotEqual(report["local_url"], report["reference_url"])
        self.assertEqual(report["errors"], 1)

    def test_malformed_or_ambiguous_rpc_results_are_not_comparisons(self):
        prefix = '{"jsonrpc":"2.0","id":1,"result":{"index":0,"roothash":"' + ROOT + '"}'
        for raw in (prefix + ',"error":null}', prefix + ',"result":null}',
                    prefix.replace('"id":1', '"id":true') + "}", "invalid JSON"):
            with self.subTest(raw=raw), patch.object(validator.urllib.request, "urlopen") as request:
                request.return_value.__enter__.return_value.read.return_value = raw.encode()
                value, err = validator.get_state_root("https://reference.invalid", 0)
                self.assertIsNone(value)
                self.assertTrue(err)

    def test_bad_range_and_nonpositive_controls_rejected_before_rpc(self):
        for args in (["--start", "1", "--end", "0"], ["--start", "-1"],
                     ["--batch", "0"], ["--workers", "0"], ["--poll-interval", "-1"]):
            with self.subTest(args=args), patch.object(sys, "argv", ["validate", *args]), \
                    patch.object(validator, "rpc_call", side_effect=AssertionError("unexpected RPC")), \
                    contextlib.redirect_stderr(io.StringIO()), contextlib.redirect_stdout(io.StringIO()):
                with self.assertRaises(SystemExit) as status:
                    validator.main()
                self.assertEqual(status.exception.code, 2)

    def test_oversized_uncompressed_and_gzip_replies_are_rejected(self):
        import gzip
        with patch.object(sys, "path", [str(SCRIPTS), *sys.path]):
            import ops_safety

        raw_big = b'{"jsonrpc":"2.0","id":1,"result":"' + b"a" * 256 + b'"}'
        val, err = ops_safety.decode_rpc_reply(raw_big, max_bytes=128)
        self.assertIsNone(val)
        self.assertTrue(err)

        gz_bomb = gzip.compress(b"0" * 4096)
        val2, err2 = ops_safety.decode_rpc_reply(gz_bomb, max_bytes=128)
        self.assertIsNone(val2)
        self.assertTrue(err2)

        with self.assertRaises(ValueError):
            ops_safety.read_bounded(io.BytesIO(b"x" * 20), max_bytes=10)
