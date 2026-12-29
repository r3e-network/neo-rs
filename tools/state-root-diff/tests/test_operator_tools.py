"""Offline checks for the JSON fixtures used by mainnet-validation.yml."""

import json
from contextlib import redirect_stderr, redirect_stdout
from io import BytesIO, StringIO
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

TOOLS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(TOOLS))

import block_downloader
import diff_state_roots


def row(height):
    return {"height": height, "block_hash": f"0x{height + 1:064x}", "state_root_hash": "0x" + "ab" * 32}


class RootComparison(unittest.TestCase):
    def compare(self, local, reference, expected_code, **metadata):
        with tempfile.TemporaryDirectory() as directory:
            left, right, report = (Path(directory) / name for name in ("left.json", "right.json", "diff.md"))
            left.write_text(json.dumps({"state_roots": local, **metadata}), encoding="utf-8")
            right.write_text(json.dumps({"state_roots": reference}), encoding="utf-8")
            args = ["diff_state_roots.py", str(left), str(right), str(report)]
            with patch.object(sys, "argv", args), redirect_stdout(StringIO()), redirect_stderr(StringIO()) as err:
                self.assertEqual(diff_state_roots.main(), expected_code, err.getvalue())
            return report.read_text(encoding="utf-8") if report.exists() else ""

    def test_reference_can_be_longer_and_hash_case_is_immaterial(self):
        reference = {**row(0), "state_root_hash": "AB" * 32}
        self.compare([row(0)], [reference, row(1)], 0, start_height=0, end_height=0)

    def test_different_blocks_with_identical_roots_do_not_match(self):
        self.compare([row(0)], [{**row(0), "block_hash": row(1)["block_hash"]}], 1)

    def test_missing_reference_height_is_a_reported_failure(self):
        report = self.compare([row(0), row(1)], [row(0)], 1)
        self.assertIn("缺失", report)
        self.assertNotIn("完美匹配", report)

    def test_root_mismatch(self):
        self.compare([row(0)], [{**row(0), "state_root_hash": "cd" * 32}], 1)

    def test_malformed_or_short_rust_range_is_not_success(self):
        for bad in ([], [row(0), row(0)], [row(0), row(2)], [{**row(0), "height": False}],
                    [{**row(0), "state_root_hash": ""}]):
            with self.subTest(local=bad):
                self.compare(bad, [row(0), row(2)], 2)
        self.compare([row(0)], [row(0)], 2, start_height=0, end_height=1)
        self.compare([row(0)], [row(0), row(0)], 2)

    def test_ambiguous_json_and_report_overwriting_an_input_are_refused(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "roots.json"
            path.write_text('{"state_roots": [], "state_roots": []}', encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "duplicate JSON field"):
                diff_state_roots.load_state_roots(path)
            original = json.dumps({"state_roots": [row(0)]})
            path.write_text(original, encoding="utf-8")
            with patch.object(sys, "argv", ["diff_state_roots.py"] + [str(path)] * 3), redirect_stderr(StringIO()):
                self.assertEqual(diff_state_roots.main(), 2)
            self.assertEqual(path.read_text(encoding="utf-8"), original)


class BlockFixture(unittest.TestCase):
    def download(self, destination, *, network=860833102, count=2, corrupt=None):
        def rpc(method, params):
            if method == "getversion":
                return {"protocol": {"network": network}}
            if method == "getblockcount":
                return count
            self.assertEqual(method, "getblock")
            height, verbose = params
            self.assertIs(verbose, True)
            block = {"index": height, "hash": row(height)["block_hash"], "size": 256,
                     "previousblockhash": row(height - 1)["block_hash"], "time": 123, "tx": []}
            return {**block, **corrupt} if height == 1 and corrupt else block

        with patch.object(block_downloader.BlockDownloader, "_rpc_call", side_effect=rpc), \
                patch.object(block_downloader.time, "sleep"):
            block_downloader.BlockDownloader("http://127.0.0.1:10332").download_blocks(0, 1, destination)

    def test_complete_fixture_has_processor_fields(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "fixtures" / "blocks.json"
            self.download(path)
            data = json.loads(path.read_text(encoding="utf-8"))
            self.assertEqual(set(data), {"network", "rpc_url", "downloaded_at", "start_height",
                                         "end_height", "block_count", "blocks"})
            self.assertEqual(data["network"], "mainnet")
            self.assertEqual(data["block_count"], 2)
            self.assertEqual([block["height"] for block in data["blocks"]], [0, 1])
            self.assertEqual(set(data["blocks"][0]), {"height", "hash", "size", "time", "tx_count", "block_data"})

    def test_wrong_chain_short_tip_and_bad_rows_preserve_prior_file(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "blocks.json"
            path.write_bytes(b"original")
            for case in ({"network": 894710606}, {"count": 1}, {"corrupt": {"index": True}},
                         {"corrupt": {"previousblockhash": "0x" + "ac" * 32}}, {"corrupt": {"tx": None}}):
                with self.subTest(case=case):
                    with self.assertRaises(ValueError):
                        self.download(path, **case)
                    self.assertEqual(path.read_bytes(), b"original")
                    self.assertEqual(list(path.parent.iterdir()), [path])

    def test_short_size_limit_and_rpc_error_leave_no_partial_output(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "blocks.json"
            with patch.object(block_downloader, "MAX_FIXTURE_BYTES", 32), self.assertRaises(ValueError):
                self.download(path)
            reply = BytesIO(b'{"jsonrpc":"2.0","id":1,"error":{"code":-1}}')
            with patch.object(block_downloader._OPENER, "open", return_value=reply), self.assertRaises(ValueError):
                block_downloader.BlockDownloader("http://127.0.0.1:10332").download_blocks(0, 1, path)
            self.assertEqual(list(path.parent.iterdir()), [])

    def test_gzip_expansion_beyond_limit_is_rejected(self):
        import gzip
        from ops_safety import decode_rpc_reply

        payload = b'{"jsonrpc":"2.0","id":1,"result":"' + (b"a" * 8192) + b'"}'
        compressed = gzip.compress(payload)
        self.assertLess(len(compressed), 256)
        result, error = decode_rpc_reply(compressed, max_bytes=1024)
        self.assertIsNone(result)
        self.assertEqual(error, "invalid JSON-RPC response")


if __name__ == "__main__":
    unittest.main()
