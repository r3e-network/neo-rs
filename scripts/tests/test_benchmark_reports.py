"""Exercise the Criterion report and gate with throwaway measurements."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


SCRIPTS = Path(__file__).resolve().parents[1]
BASH = shutil.which("bash")


class BenchmarkReports(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="benchmark reports ")
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.results = self.root / "target/criterion"
        self.results.mkdir(parents=True)
        self.report = self.root / "benchmark-results/regression-report.json"

    def estimate(self, name, mean, kind="change", timestamp=None):
        path = self.results / name / kind / "estimates.json"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps({"mean": {"point_estimate": mean}}), encoding="utf-8")
        if timestamp is not None:
            os.utime(path, (timestamp, timestamp))
        return path

    def analyze(self, code, *options):
        previous = self.report.read_bytes() if self.report.exists() else None
        result = subprocess.run(
            [sys.executable, "-I", "-B", "-X", "utf8", SCRIPTS / "analyze-bench.py",
             "--current", self.results, "--baseline", self.results,
             "--output", self.report, *options],
            cwd=self.root, capture_output=True, text=True, encoding="utf-8", timeout=15,
        )
        self.assertEqual(result.returncode, code, result.stdout + result.stderr)
        if code == 2:
            self.assertTrue(result.stderr)
            self.assertEqual(self.report.read_bytes() if self.report.exists() else None, previous)
            return
        return json.loads(self.report.read_text(encoding="utf-8"))

    def test_empty_or_fully_filtered_comparison_has_no_verdict(self):
        self.analyze(2)
        self.estimate("old", 0.25, timestamp=100)
        self.analyze(2, "--changed-since", "101")

    def test_one_invalid_selected_case_cannot_hide_behind_a_valid_case(self):
        self.estimate("valid", 0.0)
        bad = self.estimate("broken", 0)
        for text in ("{", "{}", '{"mean":{}}', '{"mean":{"point_estimate":true}}',
                     '{"mean":{"point_estimate":NaN}}', '{"mean":{"point_estimate":1e999}}'):
            with self.subTest(text=text):
                bad.write_text(text, encoding="utf-8")
                self.analyze(2)

    def test_malformed_current_mean_is_not_a_relative_only_result(self):
        self.estimate("entry", 0.25)
        self.estimate("entry", None, "new")
        self.analyze(2, "--min-abs-ns", "10000")

    def test_a_missing_or_stale_comparison_preserves_the_previous_report(self):
        self.estimate("complete", 0, timestamp=100)
        self.analyze(0, "--changed-since", "100")
        self.estimate("second", 400, "new", timestamp=100)
        self.analyze(2, "--changed-since", "100")
        self.estimate("second", 0, timestamp=99)
        self.analyze(2, "--changed-since", "100")
        self.estimate("second", 0, timestamp=101)
        self.analyze(2, "--changed-since", "101")

    def test_invalid_thresholds_cannot_suppress_a_regression(self):
        self.estimate("entry", 0.25)
        for flag, value in (("--threshold", "inf"), ("--min-abs-ns", "-1"),
                            ("--changed-since", "NaN")):
            with self.subTest(flag=flag):
                self.analyze(2, flag, value)

    def test_case_name_is_relative_to_the_selected_directory(self):
        self.results = self.root / "standalone export"
        self.estimate("group/nested/case", 0.25)
        result = self.analyze(1)
        self.assertEqual(result["regressions"][0]["name"], "group/nested/case")

    def test_cutoff_includes_equality_and_skips_unselected_bad_results(self):
        self.estimate("old", None, timestamp=99)
        self.estimate("group/at", 0.0, timestamp=100)
        self.estimate("group/after", -0.25, timestamp=101)
        result = self.analyze(0, "--changed-since", "100")
        self.assertEqual(result["total_benchmarks"], 2)
        self.assertEqual(result["no_change"][0]["name"], "group/at")
        self.assertEqual(result["improvements"][0]["name"], "group/after")

    def test_both_thresholds_include_equality(self):
        for name, mean in (("below", 59_999), ("at", 60_000), ("above", 60_001)):
            self.estimate(name, 0.2)
            self.estimate(name, mean, "new")
        result = self.analyze(1, "--threshold", "20", "--min-abs-ns", "10000")
        self.assertEqual({r["name"] for r in result["regressions"]}, {"at", "above"})
        self.assertEqual([r["name"] for r in result["no_change"]], ["below"])

    @unittest.skipUnless(os.name == "posix" and BASH, "requires POSIX Bash")
    def test_gate_requires_fresh_matching_changes_for_each_selected_case(self):
        for mode in ("silent", "missing", "stale", "partial", "different", "orphan"):
            with self.subTest(mode=mode):
                self.runner("--gate", mode, success=False)
                self.assertFalse(self.report.exists())

    @unittest.skipUnless(os.name == "posix" and BASH, "requires POSIX Bash")
    def test_gate_and_compare_analyze_only_the_comparison_pass(self):
        self.runner("--gate", "ok")
        self.assertEqual(self.report_names(), {"native_contracts", "mpt_state_root"})
        self.runner("--save-baseline", "ok")
        self.runner("--compare", "ok")
        self.assertEqual(self.report_names(), {"native_contracts", "mpt_state_root", "extra"})

    def report_names(self):
        return {r["name"] for r in json.loads(self.report.read_text(encoding="utf-8"))["no_change"]}

    def runner(self, command, mode, success=True):
        # The isolated PATH contains only fixture helpers and a fake cargo.
        tools = self.root / "tools"
        if not tools.exists():
            tools.mkdir()
            (tools / "python3").symlink_to(sys.executable)
            for name in ("cp", "date", "dirname", "find", "mkdir"):
                (tools / name).symlink_to(shutil.which(name))
            (tools / "cargo").write_text(FAKE_CARGO, encoding="utf-8")
            (tools / "cargo").chmod(0o700)
            (self.root / "scripts").mkdir()
            for script in ("bench-regression.sh", "analyze-bench.py"):
                shutil.copyfile(SCRIPTS / script, self.root / "scripts" / script)
            (self.root / "Cargo.toml").write_text("".join(
                f'[[bench]]\nname = "{name}"\nharness = false\n'
                for name in ("mpt_state_root", "native_contracts", "extra")
            ), encoding="utf-8")
        result = subprocess.run(
            [BASH, "scripts/bench-regression.sh", command], cwd=self.root,
            env={"PATH": str(tools), "MODE": mode, "HOME": str(self.root)},
            capture_output=True, text=True, timeout=30,
        )
        output = result.stdout + result.stderr
        self.assertIn("native_contracts", output)
        self.assertEqual(result.returncode == 0, success, output)


FAKE_CARGO = """#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
args = sys.argv
if args[1] == 'metadata':
    print(json.dumps({'packages': [{'name':'fixture', 'manifest_path':'Cargo.toml'}]}))
    sys.exit()
assert args[1] == 'bench'
assert '--locked' in args
assert Path(os.environ['CRITERION_HOME']) == Path.cwd() / 'target/criterion'
name = args[args.index('--bench') + 1]
mode = os.environ['MODE'] if name == 'native_contracts' else 'ok'

def sample(case, kind, mean, stale=False):
    file = Path('target/criterion') / case / kind / 'estimates.json'
    file.parent.mkdir(parents=True, exist_ok=True)
    file.write_text(json.dumps({'mean': {'point_estimate': mean}}))
    if stale:
        os.utime(file, (10, 10))

if mode == 'silent':
    sys.exit()
sample(name, 'new', 50000)
if '--save-baseline' in args:
    if os.environ['MODE'] == 'ok':
        sample('prior', 'change', 0.9)
elif mode != 'missing':
    sample('other' if mode == 'different' else name, 'change', 0.0, stale=mode == 'stale')
    if mode == 'partial':
        sample(name + '/second', 'new', 12345)
    if mode == 'orphan':
        sample(name + '/extra', 'change', 0)
"""


if __name__ == "__main__":
    unittest.main()
