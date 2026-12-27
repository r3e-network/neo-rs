"""Offline replay and persistence checks for the optional SQLite checkpoint."""

import contextlib
import importlib.util
import io
import json
import sqlite3
import tempfile
import unittest
from pathlib import Path
from unittest import mock


SCRIPT = Path(__file__).resolve().parents[1] / "mainnet-full-verify.py"
SPEC = importlib.util.spec_from_file_location("verify_checkpoint_db", SCRIPT)
verifier = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(verifier)
LOCAL = "http://local.invalid/?route=private"
REFERENCES = "http://b.invalid:80,http://a.invalid?route=reference"
ROOT = "0x" + "ab" * 32


class CheckpointDatabaseTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.directory = Path(folder.name)
        self.db = self.directory / "checkpoints" / "progress.db"
        self.calls = []
        self.failures = {}
        self.attempt = 0

    def invoke(self, *extra, checkpoint=None, local=LOCAL, references=REFERENCES, report=None, report_dir=None):
        self.calls.clear()
        self.attempt += 1
        output = self.directory / f"report-{self.attempt}.json"
        destination = ("--report-dir", str(report_dir)) if report_dir else ("--report", str(report or output))
        args = verifier.build_parser().parse_args([
            "--local", local, "--reference", references, "--parallel", "1",
            "--end", "5", *destination,
            *(checkpoint or ("--checkpoint-db", str(self.db))), *extra,
        ])

        def synthetic(client, method, params, retries):
            height, = params
            self.calls.append((client.url, height))
            fault = self.failures.get(height)
            is_local = "local.invalid" in client.url
            if fault == ("missing_local" if is_local else "missing_reference"):
                raise RuntimeError("offline")
            value = height + int(fault == "mismatch" and is_local)
            return {"index": height, "roothash": f"0x{value:064x}"}

        errors = io.StringIO()
        with (mock.patch.object(verifier.PooledRpcClient, "call", synthetic),
              contextlib.redirect_stderr(errors), contextlib.redirect_stdout(io.StringIO())):
            rc = verifier.run(args)
        self.errors = errors.getvalue()
        return rc, json.loads(output.read_bytes()) if output.exists() else None

    def stored(self):
        with contextlib.closing(sqlite3.connect(self.db)) as db:
            count, = db.execute("SELECT count FROM metadata").fetchone()
            rows = dict(db.execute("SELECT height, root FROM matches"))
        self.assertEqual(count, len(rows))
        return rows

    def test_json_and_sqlite_prove_the_same_heights_across_ranges_and_strides(self):
        legacy = "--checkpoint", str(self.directory / "legacy.json")
        for flags in (
            ["--end", "4250", "--stride", "3"],
            ["--start", "1", "--end", "4200", "--stride", "2"],
            ["--end", "4253"],  # Resume across windows while committing new batches.
            ["--start", "2", "--end", "2199", "--stride", "4", "--force-mismatch-at", "6"],
            ["--start", "2", "--end", "2", "--stride", str(2**80)],
            ["--start", "4294967295", "--end", "4294967295"],
            ["--start", "4294967295", "--end", "4294967295"],
        ):
            with self.subTest(flags=flags):
                code, expected = self.invoke(*flags, checkpoint=legacy)
                calls = list(self.calls)
                rc, actual = self.invoke(*flags)
                self.assertEqual((rc, self.calls), (code, calls))
                for key in ("generated_at", "report_path", "elapsed_secs", "heights_per_sec"):
                    expected.pop(key)
                    actual.pop(key)
                self.assertEqual(actual, expected)
        heights = json.loads(Path(legacy[1]).read_bytes())["heights"]
        self.assertEqual(self.stored(), {int(h): bytes.fromhex(v[2:]) for h, v in heights.items()})

    def test_only_matches_resume_and_negative_control_always_refetches(self):
        self.failures = {0: "missing_local", 1: "missing_reference", 2: "mismatch"}
        rc, report = self.invoke()
        self.assertEqual(rc, 1)
        self.assertIsNone(report["claimable_contiguous"])
        self.assertEqual(set(self.stored()), {3, 4, 5})
        self.failures.clear()
        rc, report = self.invoke()
        self.assertEqual((rc, report["resumed_from_checkpoint"]), (0, 3))
        saved = self.stored()
        for _ in range(2):
            rc, report = self.invoke("--force-mismatch-at", "0")
            self.assertEqual((rc, report["resumed_from_checkpoint"]), (1, 5))
            self.assertEqual([h for _, h in self.calls], [0, 0])
            self.assertTrue(report["mismatches"][0]["injected"])
            self.assertEqual(self.stored(), saved)

    def test_commit_first_then_batch_and_time_then_finally_on_interrupt(self):
        def interrupted(*_):
            for h, committed in enumerate([1, 1, 3, 4, 4]):
                if h == 3:
                    clock.return_value += verifier.Checkpoint.FLUSH_SECONDS
                yield {"height": h, "local": ROOT, "status": "match"}
                self.assertEqual(len(self.stored()), committed)
            raise KeyboardInterrupt

        with (mock.patch.object(verifier.time, "monotonic", return_value=1.0) as clock,
              mock.patch.object(verifier.Checkpoint, "BATCH_SIZE", 2),
              mock.patch.object(verifier, "_verification_rows", interrupted),
              self.assertRaises(KeyboardInterrupt)):
            self.invoke()
        self.assertEqual(set(self.stored()), set(range(5)))
        rc, report = self.invoke()
        self.assertEqual((rc, report["processed_this_run"]), (0, 1))
        self.assertEqual([h for _, h in self.calls], [5, 5])

    def test_failed_batch_rolls_back_all_new_matches_and_count(self):
        def duplicated(*_):
            for h in (0, 1, 0):
                yield {"height": h, "local": ROOT, "status": "match"}

        with mock.patch.object(verifier, "_verification_rows", duplicated):
            self.assertEqual(self.invoke(), (1, None))
        self.assertEqual(set(self.stored()), {0})
        self.assertEqual(self.invoke()[1]["processed_this_run"], 5)

    def test_endpoint_binding_is_canonical_private_and_mandatory(self):
        self.assertEqual(self.invoke()[0], 0)
        before = self.db.read_bytes()
        self.assertNotIn(b"route=", before)
        self.assertEqual(self.invoke(local="http://LOCAL.invalid:80?route=private",
                                     references="http://a.invalid/?route=reference,http://b.invalid/")[0], 0)
        self.assertFalse(self.calls)
        for changes in (dict(local="http://local.invalid/?route=other"),
                        dict(references="http://a.invalid?route=other,http://b.invalid"),
                        dict(references="http://b.invalid"),
                        dict(local="http://b.invalid", references=LOCAL + ",http://a.invalid?route=reference")):
            with self.subTest(changes=changes):
                self.assertEqual(self.invoke(**changes), (1, None))
                self.assertFalse(self.calls)
                self.assertNotIn("route=", self.errors)
                self.assertEqual(self.db.read_bytes(), before)

    def test_switching_checkpoint_flags_never_replaces_the_other_format(self):
        legacy = self.directory / "legacy.json"
        self.assertEqual(self.invoke()[0], 0)
        self.assertEqual(self.invoke(checkpoint=("--checkpoint", str(legacy)))[0], 0)
        for flag, path in (("--checkpoint", self.db), ("--checkpoint-db", legacy)):
            with self.subTest(flag=flag):
                before = path.read_bytes()
                self.assertEqual(self.invoke(checkpoint=(flag, str(path))), (1, None))
                self.assertFalse(self.calls)
                self.assertEqual(path.read_bytes(), before)

    def test_report_cannot_replace_an_existing_database_or_its_sidecars(self):
        self.assertEqual(self.invoke()[0], 0)
        original = self.db.read_bytes()
        for suffix in ("", ".lock", "-journal", "-wal", "-shm"):
            with self.subTest(suffix=suffix):
                path = Path(str(self.db) + suffix)
                if not path.exists():
                    path.write_bytes(b"keep")
                before = path.read_bytes()
                self.assertEqual(self.invoke(report=path), (2, None))
                self.assertFalse(self.calls)
                self.assertEqual(path.read_bytes(), before)
                self.assertEqual(self.invoke(report_dir=path), (2, None))
                self.assertFalse(self.calls)
                self.assertEqual(path.read_bytes(), before)
        self.assertEqual(self.db.read_bytes(), original)

    def test_report_alias_of_an_existing_checkpoint_is_not_an_independent_output(self):
        self.assertEqual(self.invoke()[0], 0)
        before = self.db.read_bytes()
        alias = self.directory / "alias.json"
        try:
            alias.hardlink_to(self.db)
        except OSError as exc:
            self.skipTest(f"hard links not supported on the temporary filesystem: {exc}")
        self.assertEqual(self.invoke(report=alias), (2, None))
        self.assertFalse(self.calls)
        self.assertEqual(self.db.read_bytes(), before)

    def test_bad_databases_are_rejected_before_any_lookup_even_outside_the_requested_range(self):
        self.assertEqual(self.invoke()[0], 0)
        original = self.db.read_bytes()
        for stmt in (
            "DROP TABLE matches", "DELETE FROM metadata", "UPDATE metadata SET version=2",
            "UPDATE metadata SET count=6.5", "DELETE FROM matches WHERE height=5",
            "UPDATE matches SET height=-1 WHERE height=5",
            "UPDATE matches SET height=4294967296 WHERE height=5",
            "UPDATE matches SET root=zeroblob(31) WHERE height=5",
            "UPDATE matches SET root=printf('%032d',0) WHERE height=5",
            "CREATE TABLE other(k INTEGER)",
        ):
            with self.subTest(stmt=stmt):
                self.db.write_bytes(original)
                with contextlib.closing(sqlite3.connect(self.db)) as db, db:
                    db.execute("PRAGMA ignore_check_constraints=ON")
                    db.execute(stmt)
                damaged = self.db.read_bytes()
                self.assertEqual(self.invoke("--end", "0"), (1, None))
                self.assertFalse(self.calls)
                self.assertEqual(self.db.read_bytes(), damaged)
        for damaged in (b"", b'{"heights":{}}', original[:100]):
            with self.subTest(length=len(damaged)):
                self.db.write_bytes(damaged)
                self.assertEqual(self.invoke(), (1, None))
                self.assertFalse(self.calls)
                self.assertEqual(self.db.read_bytes(), damaged)

    def test_mutual_exclusion_lock_and_reserved_report_paths(self):
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as error:
            self.invoke("--checkpoint", str(self.directory / "other.json"))
        self.assertEqual(error.exception.code, 2)
        for suffix in ("", ".lock", "-journal", "-wal", "-shm"):
            with self.subTest(suffix=suffix):
                self.assertEqual(self.invoke(report=str(self.db) + suffix), (2, None))
                self.assertFalse(self.calls)
                self.assertFalse(self.db.parent.exists())
        with verifier._checkpoint_writer(self.db):
            self.assertEqual(self.invoke(), (1, None))
        self.assertIn("cannot lock checkpoint", self.errors)
        self.assertFalse(self.calls)
        self.assertEqual(self.invoke()[0], 0)


if __name__ == "__main__":
    unittest.main()
