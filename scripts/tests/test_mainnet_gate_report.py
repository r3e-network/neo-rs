import argparse
import contextlib
import importlib.util
import io
import json
import runpy
import struct
import tempfile
import unittest
from pathlib import Path


MODULE_PATH = Path(__file__).resolve().parents[1] / "mainnet_gate_report.py"


def load_module():
    spec = importlib.util.spec_from_file_location("mainnet_gate_report", MODULE_PATH)
    if spec is None or spec.loader is None:
        raise ImportError(f"unable to load module from {MODULE_PATH}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def gate_output(span):
    return (
        "file exists : True\n"
        f"present : {span}\n"
        "missing : 0\n"
        "duplicates : 0\n"
        "malformed : 0\n"
        "out-of-range : 0\n"
        "GATE: PASS\n"
    )


def gate_loaded(start, end):
    return (
        f"loaded {end - start + 1} reference state roots for validation "
        f"covering heights [{start}, {end}]\n"
    )


class MainnetGateReportTests(unittest.TestCase):
    def setUp(self):
        self.module = load_module()
        tempdir = tempfile.TemporaryDirectory()
        self.addCleanup(tempdir.cleanup)
        self.tempdir = Path(tempdir.name)

    def make_args(self, import_text, import_exit_code=0, range_end=2, with_gate=True):
        gate_path = self.tempdir / "gate.log"
        import_path = self.tempdir / "import.log"
        if with_gate:
            gate_path.write_text(gate_output(range_end + 1), encoding="utf-8")
        import_path.write_text(import_text, encoding="utf-8")
        return argparse.Namespace(
            range_start=0,
            range_end=range_end,
            gate_output=str(gate_path) if with_gate else None,
            gate_ok=True,
            import_log=str(import_path),
            import_exit_code=import_exit_code,
            reference_file="reference.jsonl",
            reference_count=range_end + 1,
            config=None,
            store=None,
            acc_file=None,
            expected_stops=[],
            log_tail_n=0,
        )

    def test_gate_rejects_missing_or_fake_pass_marker(self):
        for replacement in ("GATE: FAIL\n", "GATE: PASSWORD\n"):
            with self.subTest(replacement=replacement.strip()):
                text = gate_output(3).replace("GATE: PASS\n", replacement)
                parsed = self.module.parse_gate_output(text)
                self.assertFalse(parsed["gate_pass_exact"])
                self.assertFalse(self.module.gate_effectively_passed(parsed, 3))

    def test_gate_accepts_exact_download_reference_roots_pass_message(self):
        # Exercise the downloader's actual offline completeness check.
        run_gate = runpy.run_path(str(MODULE_PATH.with_name("download_reference_roots.py")))["run_gate"]
        roots = self.tempdir / "reference.jsonl"
        roots.write_text("".join(
            json.dumps({"height": h, "roothash": f"0x{h:064x}"}) + "\n"
            for h in (2, 0, 1)
        ), encoding="utf-8")
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            self.assertTrue(run_gate(str(roots), 0, 2, str(self.tempdir / "failed.jsonl")))
        text = output.getvalue()
        self.assertIn("GATE: PASS - exactly one well-formed root for every height in range", text)
        parsed = self.module.parse_gate_output(text)
        self.assertTrue(self.module.gate_effectively_passed(parsed, 3))
        for invalid in (text.rstrip() + " extra\n", text + "GATE: FAIL\n  - malformed records present\n"):
            self.assertFalse(self.module.gate_effectively_passed(self.module.parse_gate_output(invalid), 3))

    def test_gate_tolerates_only_out_of_range_failures(self):
        base = gate_output(3).replace("out-of-range : 0\n", "out-of-range : 5\n")
        tolerated = base.replace("GATE: PASS\n", "GATE: FAIL\n  - 5 out-of-range heights\n")
        parsed = self.module.parse_gate_output(tolerated)
        self.assertEqual(parsed["gate_fail_reasons"], ["5 out-of-range heights"])
        self.assertTrue(self.module.gate_effectively_passed(parsed, 3))

        for reasons in (
            "  - 5 out-of-range heights\n  - 2 recorded fetch failures\n",
            "  - something unexpected\n",
            "",
        ):
            with self.subTest(reasons=reasons):
                text = base.replace("GATE: PASS\n", "GATE: FAIL\n" + reasons)
                parsed = self.module.parse_gate_output(text)
                self.assertFalse(self.module.gate_effectively_passed(parsed, 3))

    def test_gate_requires_explicit_zero_counters_and_exact_span(self):
        parsed = self.module.parse_gate_output(gate_output(3))
        self.assertTrue(self.module.gate_effectively_passed(parsed, 3))

        for key in ("present", "missing", "duplicates", "malformed"):
            with self.subTest(missing_counter=key):
                incomplete = dict(parsed)
                incomplete[key] = None
                self.assertFalse(self.module.gate_effectively_passed(incomplete, 3))

        extra_record = dict(parsed, present=4)
        self.assertFalse(self.module.gate_effectively_passed(extra_record, 3))

    def test_gate_rejects_ambiguous_extra_height_counts(self):
        base = gate_output(3)
        longer = base.replace("out-of-range : 0", "out-of-range : 5")
        fail = longer.replace("GATE: PASS", "GATE: FAIL\n  - 5 out-of-range heights")
        for text in (
            base.replace("out-of-range : 0\n", ""),
            longer,
            fail.replace("5 out-", "4 out-"),
            fail.replace("5", "0"),
            fail + "  - 5 out-of-range heights\n",
            fail + "out-of-range : 5\n",
            fail + "failure file: roots.failed.jsonl -> 1 recorded failures\n",
            base.replace("GATE:", "failure file: roots.failed.jsonl -> 1 recorded failures\nGATE:"),
        ):
            with self.subTest(output=text.splitlines()[-1]):
                parsed = self.module.parse_gate_output(text)
                self.assertFalse(self.module.gate_effectively_passed(parsed, 3))

    def test_failed_report_never_labels_the_range_as_verified(self):
        for log, code in (("", 0), (gate_loaded(0, 2), 1), (gate_loaded(0, 1), 0)):
            with self.subTest(exit_code=code, log_present=bool(log)):
                report, rc = self.module.build_report(self.make_args(log, code))
                self.assertEqual(rc, 1)
                self.assertIsNone(report["reference"]["verified_range"])

    def test_report_and_gate_reject_heights_outside_the_chain(self):
        for start, end in ((-1, 1), (2, 1), (2**32, 2**32)):
            args = self.make_args("")
            args.range_start, args.range_end = start, end
            with self.subTest(start=start), contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(self.module.build_report(args), ({}, 2))
                with self.assertRaises(SystemExit) as error:
                    self.module.main(["--gate-only", "--gate-output", str(args.gate_output),
                                      "--range-start", str(start), "--range-end", str(end)])
                self.assertEqual(error.exception.code, 2)

    def test_report_rejects_stale_final_height_only_log(self):
        args = self.make_args('"final_height":2\n')
        report, rc = self.module.build_report(args)
        self.assertEqual(rc, 1)
        self.assertEqual(report["status"], "partial")
        self.assertEqual(report["import"]["final_height"], 2)
        self.assertIsNone(report["verified_contiguous_prefix"])

    def test_exact_clean_without_loaded_gate_marker_is_rejected(self):
        args = self.make_args('"final_height":2\ncompleted .acc import\n')
        report, rc = self.module.build_report(args)
        self.assertEqual(rc, 1)
        self.assertEqual(report["status"], "partial")
        self.assertFalse(report["reference"]["gate"]["active"])
        self.assertIsNone(report["verified_contiguous_prefix"])

    def test_clean_with_covering_loaded_gate_marker_is_accepted(self):
        args = self.make_args(
            gate_loaded(0, 2) + '"final_height":2\ncompleted .acc import\n'
        )
        report, rc = self.module.build_report(args)
        self.assertEqual(rc, 0)
        self.assertEqual(report["status"], "clean")
        self.assertTrue(report["reference"]["gate"]["active"])
        self.assertEqual(report["reference"]["gate"]["count"], 3)
        self.assertEqual(report["reference"]["gate"]["range"], [0, 2])
        self.assertEqual(
            report["verified_contiguous_prefix"], {"start": 0, "end": 2}
        )

    def test_clean_with_non_covering_loaded_gate_marker_is_rejected(self):
        args = self.make_args(
            gate_loaded(0, 1) + '"final_height":2\ncompleted .acc import\n'
        )
        report, rc = self.module.build_report(args)
        self.assertEqual(rc, 1)
        self.assertEqual(report["status"], "partial")
        self.assertEqual(report["reference"]["gate"]["range"], [0, 1])
        self.assertIsNone(report["verified_contiguous_prefix"])

    def test_bounded_partial_run_has_null_prefix(self):
        args = self.make_args('"final_height":1\ncompleted .acc import\n')
        report, rc = self.module.build_report(args)
        self.assertEqual(rc, 1)
        self.assertEqual(report["status"], "partial")
        self.assertEqual(report["import"]["final_height"], 1)
        self.assertIsNone(report["verified_contiguous_prefix"])

    def test_report_requires_actual_gate_output(self):
        args = self.make_args(
            '"final_height":2\ncompleted .acc import\n', with_gate=False
        )
        report, rc = self.module.build_report(args)
        self.assertEqual(rc, 1)
        self.assertEqual(report["status"], "gate_failed")
        self.assertFalse(report["reference"]["gate"]["passed"])
        self.assertIsNone(report["reference"]["gate"]["raw"])
        self.assertIsNone(report["verified_contiguous_prefix"])

    def test_divergence_does_not_claim_prefix_on_resumed_store(self):
        computed = "0x" + "11" * 32
        expected = "0x" + "22" * 32
        mismatch = (
            f"state root mismatch at height 1: computed {computed}, "
            f"expected {expected}, put_count 1, del_count 0\n"
        )
        args = self.make_args(
            gate_loaded(0, 2) + mismatch, import_exit_code=1
        )
        report, rc = self.module.build_report(args)
        self.assertEqual(rc, 1)
        self.assertEqual(report["status"], "diverged")
        self.assertEqual(report["first_divergence"]["height"], 1)
        self.assertIsNone(report["verified_contiguous_prefix"])

    def test_aborted_flush_checkpoint_does_not_claim_prefix(self):
        args = self.make_args('"persisted_height":1\n', import_exit_code=1)
        report, rc = self.module.build_report(args)
        self.assertEqual(rc, 1)
        self.assertEqual(report["status"], "aborted")
        self.assertEqual(report["import"]["last_flush_height"], 1)
        self.assertIsNone(report["verified_contiguous_prefix"])


class OfflineGateReportTests(unittest.TestCase):
    def setUp(self):
        self.module = load_module()
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        base = Path(tmp.name)
        self.run_dir = base / "offline"
        self.run_dir.mkdir()
        self.summary = self.run_dir / "last-run.json"
        self.audit = self.run_dir / "verified.jsonl"
        self.acc = base / "chain.0.acc"
        self.reference = base / "roots.jsonl"
        self.gate = base / "gate.log"
        self.log = base / "verifier.log"
        # The offline reporter validates .acc framing at the audit boundaries.
        # The verifier alone interprets block payloads and indexes unsorted roots.
        self.package = struct.pack("<II", 0, 4) + (struct.pack("<I", 120) + bytes(120)) * 4
        self.acc.write_bytes(self.package)
        self.rows = [
            dict(height=h, state_root=f"0x{h + 1:064x}", block_hash=f"0x{h + 10:064x}",
                 transaction_count=h, receipt_count=0, receipts_verified=False,
                 offline_block_offset=8 + 124 * h, offline_next_offset=8 + 124 * (h + 1))
            for h in range(4)
        ]
        self.reference.write_text("".join(
            json.dumps({"height": h, "roothash": self.rows[h]["state_root"]}) + "\n"
            for h in (2, 0, 1)
        ), encoding="utf-8")
        self.heading = f"output      : {self.reference}\nrange       : [0, 2]  (3 heights)\n"
        self.gate.write_text(self.heading + gate_output(3), encoding="utf-8")
        self.log.write_text("", encoding="utf-8")
        self.record = dict(
            source=str(self.acc), reference_roots=str(self.reference),
            network="mainnet", execution_mode="canonical", package_start=0, package_end=3,
            initial_height=None, complete_for_target=True, local_replay_only=False,
            receipts_verified=False, target_height=2, verified_through=2,
            blocks_executed_this_run=3, reference_roots_compared=3,
        )
        self.save(self.record, self.rows[:3])
        self.args = argparse.Namespace(
            range_start=1, range_end=2, offline_run=str(self.run_dir), gate_output=str(self.gate),
            gate_ok=True, import_log=str(self.log), import_exit_code=0, acc_file=str(self.acc),
            reference_file=str(self.reference), reference_count=3, config=None, store=None,
            expected_stops=[1], log_tail_n=3,
        )

    def save(self, record, rows):
        self.summary.write_text(json.dumps(record), encoding="utf-8")
        self.audit.write_text("".join(json.dumps(row) + "\n" for row in rows), encoding="utf-8")

    def rejected(self, status="partial"):
        report, rc = self.module.build_report(self.args)
        self.assertEqual(rc, 1)
        self.assertEqual(report["status"], status)
        self.assertIsNone(report["verified_contiguous_prefix"])
        self.assertIsNone(report["reference"]["verified_range"])
        return report

    def test_offline_cli_replays_from_genesis_and_claims_only_requested_subrange(self):
        out = self.run_dir / "report.json"
        with contextlib.redirect_stdout(io.StringIO()):
            rc = self.module.main([
                "--offline-run", str(self.run_dir), "--acc-file", str(self.acc),
                "--reference-file", str(self.reference), "--gate-output", str(self.gate),
                "--range-start", "1", "--range-end", "2", "--import-exit-code", "0",
                "--import-log", str(self.log), "--out", str(out),
            ])
        self.assertEqual(rc, 0)
        report = json.loads(out.read_text(encoding="utf-8"))
        self.assertEqual(report["status"], "clean")
        self.assertEqual(report["verified_contiguous_prefix"], {"start": 1, "end": 2})
        self.assertEqual(report["campaign"]["span"], 2)
        self.assertEqual(report["reference"]["gate"]["range"], [0, 2])
        self.assertEqual(report["reference"]["gate"]["count"], 3)
        self.assertEqual(report["reference"]["record_count"], 3)
        self.assertEqual(report["import"]["final_height"], 2)
        self.assertIn("mainnet-state-verifier", report["claim"])
        self.assertNotIn("in-import", report["claim"])

    def test_offline_requires_gate_and_exit_even_with_complete_summary(self):
        self.args.gate_ok = False
        self.rejected("gate_failed")
        self.args.gate_ok = True
        self.gate.write_text(self.heading + gate_output(2), encoding="utf-8")
        self.rejected("gate_failed")
        self.gate.write_text(self.heading + gate_output(3), encoding="utf-8")
        self.args.import_exit_code = 1
        self.assertFalse(self.rejected("aborted")["import"]["clean_completion"])

    def test_offline_divergence_ignores_old_success_artifacts(self):
        actual, expected = ("0x" + char * 64 for char in ("a", "b"))
        self.log.write_text(
            f"Error: offline state root mismatch at height 1: local={actual} reference={expected}\n",
            encoding="utf-8",
        )
        for code in (1, 0):
            self.args.import_exit_code = code
            report = self.rejected("diverged")
            self.assertEqual(report["abort_height"], 1)
            self.assertTrue(report["first_divergence"]["is_known_expected_stop"])
            self.assertEqual(report["first_divergence"]["computed"], actual)
            self.assertEqual(report["first_divergence"]["expected"], expected)
            self.assertIsNone(report["import"]["final_height"])

    def test_offline_earlier_target_remains_partial(self):
        self.save(dict(self.record, target_height=1, verified_through=1,
                       blocks_executed_this_run=2, reference_roots_compared=2), self.rows[:2])
        report = self.rejected()
        self.assertEqual(report["import"]["final_height"], 1)
        self.save(dict(self.record, complete_for_target=False, verified_through=1,
                       blocks_executed_this_run=2, reference_roots_compared=2), self.rows[:2])
        report = self.rejected()
        self.assertEqual(report["import"]["final_height"], 1)
        self.assertFalse(report["import"]["clean_completion"])

    def test_offline_preflight_checks_the_range_and_file_before_execution(self):
        header = self.heading
        for heading in (
            "", header.splitlines(keepends=True)[0], header.splitlines(keepends=True)[1],
            header.replace("[0, 2]", "[1, 3]"),
            header.replace(str(self.reference), str(self.acc)),
            header + header,
        ):
            with self.subTest(lines=heading.count("\n")), contextlib.redirect_stdout(io.StringIO()):
                self.gate.write_text(heading + gate_output(3), encoding="utf-8")
                rc = self.module.main([
                    "--gate-only", "--offline-run", str(self.run_dir), "--gate-output", str(self.gate),
                    "--range-start", "1", "--range-end", "2", "--reference-file", str(self.reference),
                ])
                self.assertEqual(rc, 1)
                self.rejected("gate_failed")

    def test_offline_counts_extra_roots_without_expanding_the_claim(self):
        self.args.reference_count = None
        with self.reference.open("a", encoding="utf-8") as out:
            out.write(json.dumps({"height": 3, "roothash": self.rows[3]["state_root"]}))
        run_gate = runpy.run_path(str(MODULE_PATH.with_name("download_reference_roots.py")))["run_gate"]
        with self.gate.open("w", encoding="utf-8") as out, contextlib.redirect_stdout(out):
            self.assertFalse(run_gate(str(self.reference), 0, 2, str(self.run_dir / "failed.jsonl")))
        report, rc = self.module.build_report(self.args)
        self.assertEqual(rc, 0)
        self.assertEqual(report["reference"]["record_count"], 4)
        self.assertEqual(report["reference"]["gate"]["count"], 3)
        self.assertEqual(report["reference"]["verified_range"], [1, 2])

    def test_offline_gate_is_bound_to_genesis_range_and_reference(self):
        heading = self.heading
        self.gate.write_text(heading + gate_output(3), encoding="utf-8")
        self.assertEqual(self.module.build_report(self.args)[1], 0)
        for other in (
            heading.replace("[0, 2]", "[1, 3]"),
            heading.replace(str(self.reference), str(self.acc)),
            heading + "present : 0\n",
        ):
            self.gate.write_text(other + gate_output(3), encoding="utf-8")
            self.rejected("gate_failed")

    def test_offline_rejects_unbound_or_resumed_summary_and_wrong_types(self):
        for key, value in (
            ("network", "testnet"), ("execution_mode", "verify"), ("initial_height", 0),
            ("complete_for_target", 1), ("local_replay_only", 0), ("receipts_verified", 0),
            ("package_start", False), ("package_end", 2), ("target_height", 2.0),
            ("verified_through", 1), ("blocks_executed_this_run", 2),
            ("reference_roots_compared", 3.0), ("reference_roots_compared", 2),
            ("source", str(self.reference)), ("reference_roots", str(self.acc)),
        ):
            with self.subTest(key=key, value=value):
                self.save({**self.record, key: value}, self.rows[:3])
                self.rejected()
        for key in self.record:
            with self.subTest(omitted=key):
                self.save({k: v for k, v in self.record.items() if k != key}, self.rows[:3])
                self.rejected()
        self.summary.write_text('{"network":"testnet",' + json.dumps(self.record)[1:], encoding="utf-8")
        self.rejected()

    def test_offline_no_fallback_to_legacy_markers_on_broken_artifacts(self):
        self.log.write_text(gate_loaded(0, 2) + '"final_height":2\ncompleted .acc import\n', encoding="utf-8")
        for path in (self.summary, self.audit, self.reference, self.acc):
            with self.subTest(missing=path.name):
                saved = path.read_bytes()
                path.unlink()
                try:
                    self.rejected("gate_failed" if path == self.reference else "partial")
                finally:
                    path.write_bytes(saved)
        for data in (b"{}", b"\xff", b'{"network": NaN}', b"[]"):
            self.summary.write_bytes(data)
            self.rejected()

    def test_offline_rejects_invalid_rows_and_inconsistent_boundaries(self):
        for key, value in (
            ("height", True), ("height", 0), ("transaction_count", -1), ("receipt_count", False),
            ("state_root", "0x" + "x" * 64), ("block_hash", None), ("receipts_verified", 0),
            ("offline_block_offset", 133), ("offline_next_offset", 256.0), ("offline_next_offset", 130),
        ):
            with self.subTest(key=key, value=value):
                self.save(self.record, [self.rows[0], {**self.rows[1], key: value}, self.rows[2]])
                self.rejected()
        self.save(self.record, self.rows[:3])
        audit = self.audit.read_bytes()
        for data in (
            audit.rstrip(), audit + b"\n", audit + audit, audit.split(b"\n", 1)[1],
            audit.replace(b'"height": 0', b'"height":1,"height":0'),
            audit.replace(b'"offline_block_offset": 8', b'"offline_block_offset": 9'),
            audit.replace(b'"offline_next_offset": 380', b'"offline_next_offset": 381'),
            b"x" * 65537 + b"\n", b"\xff\n",
        ):
            self.audit.write_bytes(data)
            self.rejected()

    def test_offline_full_package_rejects_truncated_header_and_trailing_bytes(self):
        complete = struct.pack("<II", 0, 3) + self.package[8:380]
        self.acc.write_bytes(complete)
        self.save(dict(self.record, package_end=2), self.rows[:3])
        self.assertEqual(self.module.build_report(self.args)[1], 0)
        for data in (b"", complete[:7], struct.pack("<II", 1, 2) + complete[8:],
                     complete[:-1], complete + b"\x00"):
            self.acc.write_bytes(data)
            self.rejected()


if __name__ == "__main__":
    unittest.main()
