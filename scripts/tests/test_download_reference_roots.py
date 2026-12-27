"""Offline tests of the real downloader, including its workers and JSONL gate."""

import contextlib
import importlib.util
import io
import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock


MODULE = Path(__file__).resolve().parents[1] / "download_reference_roots.py"
SPEC = importlib.util.spec_from_file_location("download_reference_roots", MODULE)
downloader = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(downloader)
ROOT = "0x" + "ab" * 32
OTHER = "0x" + "cd" * 32


def record(height, root=ROOT):
    return json.dumps({"height": height, "roothash": root})


def response(**changes):
    obj = {"jsonrpc": "2.0", "id": 1, "result": {"index": 1, "roothash": ROOT}}
    obj.update(changes)
    return json.dumps(obj).encode()


class DownloadTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.output = Path(tmp.name) / "roots.jsonl"
        self.failed = Path(str(self.output) + ".failed.jsonl")
        self.http, self.https = mock.Mock(), mock.Mock()
        for scheme, constructor in (("HTTP", self.http), ("HTTPS", self.https)):
            patch = mock.patch.object(downloader.http.client, scheme + "Connection", constructor)
            patch.start()
            self.addCleanup(patch.stop)
            reply = constructor.return_value.getresponse.return_value
            reply.status = 200
            reply.read.return_value = response()
        self.reply = self.http.return_value.getresponse.return_value

    def invoke(self, *options):
        args = [
            "--start", "1", "--end", "1", "--output", str(self.output),
            "--workers-per-seed", "1", "--retries", "1",
        ]
        if "--seeds" not in options:
            args.extend(["--seeds", "example.invalid"])
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            rc = downloader.main([*args, *options])
        self.log = out.getvalue()
        return rc

    def test_https_preserves_route_query_and_default_tls_port(self):
        self.assertEqual(self.invoke("--seeds", "https://example.invalid/rpc/v1?route=one"), 0)
        self.https.assert_called_once_with("example.invalid", 443, timeout=30.0)
        self.http.assert_not_called()
        request = self.https.return_value.request.call_args
        self.assertEqual(request.args, ("POST", "/rpc/v1?route=one"))
        self.assertEqual(json.loads(request.kwargs["body"]),
                         {"jsonrpc": "2.0", "method": "getstateroot", "id": 1, "params": [1]})
        self.assertNotIn("route=one", self.log)

    def test_explicit_ports_ipv6_and_bare_seed_defaults(self):
        for raw, host, port in (
            ("seed1.neo.org", "seed1.neo.org", 10332),
            ("seed1.neo.org:20332", "seed1.neo.org", 20332),
            ("http://example.invalid", "example.invalid", 80),
            ("http://[::1]:10332/", "::1", 10332),
        ):
            with self.subTest(raw=raw):
                self.output.unlink(missing_ok=True)
                self.http.reset_mock()
                self.assertEqual(self.invoke("--seeds", raw), 0)
                self.http.assert_called_once_with(host, port, timeout=30.0)
        self.output.unlink(missing_ok=True)
        self.assertEqual(self.invoke("--port", "30332"), 0)
        self.assertEqual(self.http.call_args.args, ("example.invalid", 30332))

    def test_seed_deduplication_preserves_distinct_routes_and_protocols(self):
        seeds = downloader.parse_seeds(
            ["a:80,http://A/,https://a:80", "http://a/path,http://a/path?version=2"], 10332)
        self.assertEqual(len(seeds), 4)

    def rejected_replies(self, bodies):
        for body in bodies:
            with self.subTest(body=body):
                self.output.unlink(missing_ok=True)
                self.failed.unlink(missing_ok=True)
                self.reply.read.return_value = body
                self.assertEqual(self.invoke(), 1)
                self.assertEqual(self.output.read_bytes(), b"")
                self.assertEqual(json.loads(self.failed.read_bytes())["height"], 1)

    def test_requires_unambiguous_rpc_envelope(self):
        self.rejected_replies([
            response(jsonrpc="1.0"), response(id=True), response(id=1.0), response(id=2),
            response(error=None), response(error={}), response(result=None),
            response().replace(b'"id": 1', b'"id": 9, "id": 1'),
            response().replace(b'"index": 1', b'"ind\\u0065x": 1, "index": 1'),
        ])

    def test_rejects_wrong_or_noninteger_height_even_with_valid_root(self):
        self.rejected_replies([response(result={"roothash": ROOT})] + [
            response(result={"index": index, "roothash": ROOT})
            for index in (0, True, 1.0, "1", None)
        ])

    def test_rejects_invalid_or_conflicting_roots(self):
        self.rejected_replies([
            response(result={"index": 1, **fields}) for fields in (
                {"roothash": int("1" * 64)}, {"roothash": None, "rootHash": ROOT},
                {"roothash": ROOT, "rootHash": OTHER}, {"roothash": ROOT, "rootHash": None},
                {"rootHash": "xy" * 32}, {"roothash": ROOT[:-1]},
            )
        ])

    def test_accepts_compatible_aliases_and_retries_without_mislabeling(self):
        self.reply.read.side_effect = [
            response(result={"index": 2, "roothash": OTHER}),
            response(result={"index": 1, "rootHash": "AB" * 32}),
            response(result={"index": 2, "roothash": ROOT, "rootHash": ROOT.upper()}),
        ]
        self.assertEqual(self.invoke("--end", "2", "--retries", "2", "--backoff-base", "0"), 0)
        self.assertEqual(self.output.read_text().splitlines(), [record(1), record(2)])
        self.assertEqual(self.http.call_count, 2)

    def test_bad_options_fail_before_io(self):
        for options in (
            ("--start", "-1"), ("--start", "4294967296", "--end", "4294967296"),
            ("--end", "0"), ("--workers-per-seed", "0"), ("--retries", "-1"),
            ("--port", "0"), ("--port", "65536"), ("--timeout", "nan"),
            ("--timeout", "0"), ("--backoff-base", "-1"), ("--backoff-max", "inf"),
            ("--progress-interval", "0"), ("--fsync-every", "0"),
            ("--seeds", "ftp://a"), ("--seeds", "http://a:0"), ("--seeds", "[::1"),
            ("--seeds", "https://a/rpc#bad"), ("--seeds", "http://user@a"),
        ):
            with self.subTest(options=options):
                self.assertEqual(self.invoke("--verify-only", *options), 2)
        self.assertFalse(self.output.exists())
        self.assertFalse(self.failed.exists())
        self.http.assert_not_called()

    def test_invalid_download_endpoint_is_a_usage_error(self):
        self.assertEqual(self.invoke("--seeds", "https://example.invalid:nan"), 2)
        self.assertFalse(self.output.exists())
        self.http.assert_not_called()
        self.https.assert_not_called()

    def test_rejects_same_output_and_failure_file_including_hard_links(self):
        self.assertEqual(self.invoke("--failed-output", str(self.output)), 2)
        self.assertFalse(self.output.exists())
        self.output.touch()
        try:
            os.link(self.output, self.failed)
        except OSError:
            self.skipTest("hard links unavailable")
        self.assertEqual(self.invoke(), 2)
        self.assertEqual(self.output.read_bytes(), b"")
        self.http.assert_not_called()

    def test_gate_and_resume_require_the_same_strict_row(self):
        good = record(1)
        for line in (
            record(True), record(1.25), record("1"), record(1.0),
            good.replace('"height": 1', '"height": 0, "heig\\u0068t": 1'),
            good.replace('"roothash":', f'"roothash": "{OTHER}", "roothash":'),
            good.replace("{", '{"index": 1, '), good.replace("{", f'{{"root": "{ROOT}", '),
            record(1, " " + ROOT), record(1, ROOT + "\n"), record(1, None),
            '{"height": 1}', "not json",
        ):
            with self.subTest(line=line):
                self.http.reset_mock()
                self.output.write_text(line)
                self.assertEqual(self.invoke("--verify-only"), 1)
                self.assertEqual(downloader.load_present_bitset(str(self.output), 1, 1)[1], 0)
                self.assertEqual(self.invoke("--end", "2"), 1)
                self.assertEqual(self.output.read_text(), line)
                self.http.assert_not_called()

    def test_gate_rejects_rows_incompatible_with_rust_line_reader(self):
        for raw in (record(1).encode().ljust(65536) + b"\n", b"\xff", b'{"height":1,"roothash":NaN}'):
            with self.subTest(length=len(raw)):
                self.http.reset_mock()
                self.output.write_bytes(raw)
                self.assertEqual(self.invoke("--verify-only"), 1)
                self.assertEqual(self.invoke("--end", "2"), 1)
                self.assertEqual(self.output.read_bytes(), raw)
                self.http.assert_not_called()

    def test_rejects_duplicates_or_out_of_range_rows_before_fetch(self):
        for extra in (1, 3):
            with self.subTest(extra=extra):
                self.http.reset_mock()
                old = record(1) + "\n" + record(extra) + "\n"
                self.output.write_text(old)
                self.assertEqual(self.invoke("--end", "2"), 1)
                self.assertEqual(self.output.read_text(), old)
                self.http.assert_not_called()

    def test_resume_after_final_record_without_newline(self):
        original = record(2, ROOT.upper()).encode()
        self.output.write_bytes(original)
        self.assertEqual(self.invoke("--end", "2"), 0)
        self.assertEqual(self.output.read_bytes().splitlines(), [original, record(1).encode()])
        self.http.return_value.request.assert_called_once()
        self.assertEqual(self.invoke("--verify-only", "--end", "2"), 0)
        self.assertIn("GATE: PASS - exactly one well-formed root for every height in range", self.log)

    def test_failure_history_blocks_gate_until_separate_retry_is_selected(self):
        self.output.write_text(record(1))
        self.failed.write_text('{"height":1,"error":"previous failure"}')
        before = self.failed.read_bytes()
        self.assertEqual(self.invoke("--verify-only"), 1)
        new = self.output.with_suffix(".retry")
        self.assertEqual(self.invoke("--verify-only", "--failed-output", str(new)), 0)
        self.assertFalse(new.exists())
        self.assertEqual(self.failed.read_bytes(), before)
        self.http.assert_not_called()

    def test_short_write_even_of_only_the_newline_cannot_pass(self):
        write = os.write
        with mock.patch.object(os, "write", side_effect=lambda fd, buf: write(fd, buf[:-1])):
            self.assertEqual(self.invoke(), 1)
        self.assertNotIn("GATE: PASS", self.log)

    def test_worker_write_error_is_reported_to_the_caller(self):
        with mock.patch.object(os, "write", side_effect=OSError("write failed")), \
                mock.patch.object(downloader.threading, "excepthook") as uncaught:
            self.assertEqual(self.invoke(), 1)
        self.assertIn("write failed", self.log)
        self.assertNotIn("GATE: PASS", self.log)
        uncaught.assert_not_called()

    def test_sync_failure_at_batch_or_shutdown_cannot_pass(self):
        for every in (1, 2000):
            with self.subTest(every=every):
                self.output.unlink(missing_ok=True)
                with mock.patch.object(os, "fsync", side_effect=[OSError("sync failed"), None, None]):
                    self.assertEqual(self.invoke("--fsync-every", str(every)), 1)
                self.assertNotIn("GATE: PASS", self.log)
                self.assertIn("sync failed", self.log)


if __name__ == "__main__":
    unittest.main()
