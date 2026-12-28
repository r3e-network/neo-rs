"""Exercise all four source comparison commands without external requests."""

import contextlib
import io
import runpy
import sys
import tempfile
import unittest
import urllib.error
from pathlib import Path
from unittest.mock import patch

SCRIPTS = Path(__file__).resolve().parents[1]
with patch.object(sys, "path", [str(SCRIPTS), *sys.path]):
    import csharp_sources as sources

URL = "https://raw.githubusercontent.com/neo-project/neo/v3.11.6/src/Neo/SmartContract/Native/StdLib.cs"


def status(code):
    return urllib.error.HTTPError(URL, code, "fixture", {}, io.BytesIO(b"error"))


class ReferenceSourceTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.cache = Path(temp.name) / "sources"
        mocks = contextlib.ExitStack()
        self.addCleanup(mocks.close)
        mocks.enter_context(patch.object(sys, "path", list(sys.path)))
        mocks.enter_context(patch.object(sources, "CACHE_DIR", self.cache))
        self.open = mocks.enter_context(patch("urllib.request.urlopen"))
        self.wait = mocks.enter_context(patch("time.sleep"))
        mocks.enter_context(contextlib.redirect_stderr(io.StringIO()))

    def test_transient_failure_then_success_uses_same_ref_and_cache(self):
        self.open.side_effect = [status(503), TimeoutError(), io.BytesIO(b"example")]
        self.assertEqual(sources.fetch_text(URL), "example")
        self.assertEqual([c.args for c in self.open.call_args_list], [(URL,)] * 3)
        self.assertEqual([c.args for c in self.wait.call_args_list], [(1,), (2,)])
        self.assertEqual(sources.fetch_text(URL, offline=True), "example")
        self.assertEqual(sources.fetch_text(URL), "example")
        self.assertEqual(self.open.call_count, 3)
        self.assertEqual(len(list(self.cache.iterdir())), 1)

    def test_failed_or_missing_source_never_enters_cache(self):
        for code, attempts in [(404, 1), (403, 1), (503, 3), (504, 3)]:
            with self.subTest(code=code):
                self.open.reset_mock()
                self.wait.reset_mock()
                self.open.side_effect = [status(code) for _ in range(attempts)]
                with self.assertRaisesRegex(RuntimeError, f"HTTP {code}"):
                    sources.fetch_text(URL)
                self.assertEqual(self.open.call_count, attempts)
                self.assertEqual(self.wait.call_count, attempts - 1)
                self.assertFalse(list(self.cache.glob("*")))

    def test_empty_cache_and_changed_ref_do_not_substitute_another_source(self):
        self.open.side_effect = [io.BytesIO(b"v1"), io.BytesIO(b"v2")]
        self.assertEqual(sources.fetch_text(URL), "v1")
        with self.assertRaises(FileNotFoundError):
            sources.fetch_text(URL.replace("v3.11.6", "v3.11.5"), offline=True)
        entry, = self.cache.iterdir()
        entry.write_bytes(b"")
        with self.assertRaisesRegex(RuntimeError, "empty cached source"):
            sources.fetch_text(URL, offline=True)
        self.assertEqual(self.open.call_count, 1)
        self.assertEqual(sources.fetch_text(URL), "v2")
        self.assertEqual(entry.read_bytes(), b"v2")

    def test_invalid_source_and_interrupted_write_leave_no_cache(self):
        self.open.side_effect = [io.BytesIO(b""), io.BytesIO(b"\xff"), io.BytesIO(b"valid")]
        for _ in range(2):
            with self.assertRaises(RuntimeError):
                sources.fetch_text(URL)
        with patch.object(Path, "replace", side_effect=OSError("storage unavailable")):
            with self.assertRaisesRegex(OSError, "storage unavailable"):
                sources.fetch_text(URL)
        self.assertFalse(list(self.cache.glob("*")))

    def test_offline_miss_and_fetch_failure_exit_as_tool_errors(self):
        for name in ("native", "opcode", "p2p", "syscall"):
            script = str(SCRIPTS / f"verify-{name}-parity.py")
            for flags in (["--offline"], []):
                with self.subTest(name=name, flags=flags):
                    self.open.reset_mock()
                    self.open.side_effect = [status(503) for _ in range(3)]
                    stderr = io.StringIO()
                    with patch.object(sys, "argv", [script] + flags), contextlib.redirect_stderr(stderr):
                        with self.assertRaises(SystemExit) as error:
                            runpy.run_path(script, run_name="__main__")
                    self.assertEqual(error.exception.code, 2)
                    self.assertIn("offline" if flags else "HTTP 503", stderr.getvalue())
                    self.assertEqual(self.open.call_count, 0 if flags else 3)
                    self.assertFalse(list(self.cache.glob("*")))


if __name__ == "__main__":
    unittest.main()
