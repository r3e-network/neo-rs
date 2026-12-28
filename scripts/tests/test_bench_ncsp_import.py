"""Exercise the import harness with synthetic inputs and a fake child only."""
import hashlib
import http.client
import importlib.util
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch
from urllib.parse import urlsplit


path = Path(__file__).parents[1] / "benchmark" / "bench_ncsp_import.py"
spec = importlib.util.spec_from_file_location("bench_ncsp_import", path)
bench = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bench)

SNAPSHOT = (b"INFO completed verifiable NCSP v3 state snapshot import cutoff_height=1 "
            b"\x1b[3mtip_height\x1b[0m\x1b[2m=\x1b[0m16 elapsed_secs=1\n")
LOG = SNAPSHOT + b"INFO neo: NCSP import completed via_import_acc=false start_height=0 final_height=16\n"
LEGACY = (SNAPSHOT + b"INFO neo: NCSP v3 import completed start_height=0 final_height=16 traceable_window_start=1\n"
          b"INFO neo: NCSP v3 import completed and --import-only is set; shutting down\n")


class BenchImport(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.base = Path(temp.name).absolute()
        self.work = self.base / "bench"
        self.work.mkdir()
        self.saved = self.work / "existing"
        self.saved.write_bytes(b"keep")
        self.key = "ab" * 1952
        self.root = "0x" + "be" * 32
        self.block = "0x" + "0c" * 32
        self.anchors = [
            {"getblockhash": self.block, "getstateroot": {
                "index": 16, "roothash": self.root, "version": 0,
                "witnesses": [{"invocation": value, "verification": "AQ=="}]}}
            for value in ["AA==", "Aw=="]
        ]
        self.records = self.base / "anchors"
        self.records.write_text(json.dumps(self.anchors))
        for label in ["baseline", "candidate"]:
            (self.base / label).write_bytes(label.encode())
        (self.base / "operator").write_text(self.key + "\n")
        self.package = self.base / "fixture"
        self.package.write_bytes(b"NCSP\x03\0\0\0" + bytes(64))
        (self.base / "fixture.sig").write_bytes(
            b"NMS1\x01\0\0\0" + bytes.fromhex(self.key) + bytes(3309))
        self.pin = hashlib.sha256(self.package.read_bytes()).hexdigest()
        self.args = ["--baseline", str(self.base / "baseline"), "--candidate", str(self.base / "candidate"),
                     "--network", "testnet", "--package", str(self.package), "--package-sha256", self.pin,
                     "--operator-key", str(self.base / "operator"), "--rpc-anchors", str(self.records),
                     "--work-parent", str(self.work), "--trusted-state-root", "16:" + self.root]
        self.processes = []
        self.failure = None

    def child(self, command, cwd, env, log):
        self.processes.append(cwd)
        self.assertEqual(cwd.parent, self.work)
        self.assertNotIn("NEO_IMPORT_ACC", env)
        self.assertNotIn("PRIVATE_TEST", env)
        self.assertEqual(env["NEO_NCSP_ML_DSA_PUBKEY"], self.key)
        storage = cwd / "chain"
        self.assertFalse(any(storage.iterdir()))
        self.assertEqual(list(map(str, command[1:])), [
            "--network", "testnet", "--backend", "mdbx", "--storage", str(storage),
            "--import-ncsp", str(self.package), "--trusted-state-root", "16:" + self.root, "--import-only",
        ])
        for i, url in enumerate(env["NEO_NCSP_STATE_ROOT_RPC"].split(",")):
            if i and self.failure == "missing":
                continue
            endpoint = urlsplit(url)
            self.assertEqual(endpoint.hostname, "127.0.0.1")
            for n, method in enumerate(["getstateroot", "getblockhash"], 1):
                rpc = http.client.HTTPConnection(endpoint.hostname, endpoint.port, timeout=3)
                bad = self.failure == "request"
                body = {"jsonrpc": "2.0", "method": method, "params": [15 if bad else 16], "id": n}
                rpc.request("POST", endpoint.path, json.dumps(body))
                response = rpc.getresponse()
                self.assertEqual(response.status, 400 if bad else 200)
                if not bad:
                    self.assertEqual(json.loads(response.read()),
                                     {"jsonrpc": "2.0", "id": n, "result": self.anchors[i][method]})
                rpc.close()
        (storage / "mdbx.dat").write_bytes(b"synthetic")
        log.write(LOG if self.failure != "log" else LOG.replace(b"final_height=16", b"final_height=160"))
        if self.failure == "change":
            self.package.write_bytes(b"changed")
        return int(self.failure == "exit"), float(len(self.processes)), 1024 * len(self.processes)

    def run_fake(self):
        with patch.dict(os.environ, NEO_IMPORT_ACC="ignore", PRIVATE_TEST="secret"), \
                patch.object(bench, "measure", self.child), \
                patch.object(bench, "allocation", return_value=(1, 4096)):
            return bench.benchmark(bench.parse(self.args))

    def check_cleanup(self):
        self.assertEqual(list(self.work.iterdir()), [self.saved])
        self.assertEqual(self.saved.read_bytes(), b"keep")

    def test_balanced_independent_processes_and_medians(self):
        result = self.run_fake()
        self.check_cleanup()
        self.assertEqual(len(set(self.processes)), 8)
        self.assertEqual([entry["label"] for entry in result["runs"]],
                         ["baseline" if x == "a" else "candidate" for x in "abbabaab"])
        self.assertEqual(result["sha256"]["package"], self.pin)
        self.assertNotEqual(result["sha256"]["baseline"], result["sha256"]["candidate"])
        self.assertEqual(result["medians"]["baseline"]["elapsed_seconds"], 5)
        self.assertEqual(result["medians"]["candidate"]["ru_maxrss_kib"], 4096)
        self.assertTrue(all(len(run["anchor_reads"]) == 4 and run["allocated_bytes"] == 4096
                            and run["exit_code"] == 0 for run in result["runs"]))
        self.assertNotIn(self.key, json.dumps(result))

    def test_failure_aborts_before_second_import_and_leaves_existing_files(self):
        for problem in ["exit", "missing", "request", "log", "change"]:
            with self.subTest(problem=problem):
                self.failure = problem
                self.processes.clear()
                with self.assertRaises(ValueError):
                    self.run_fake()
                self.assertEqual(len(self.processes), 1)
                self.check_cleanup()

    def test_anchor_mismatch_or_bad_pin_fails_before_start(self):
        for field, value in [("index", 16.0), ("index", 17), ("roothash", self.block),
                             ("getblockhash", self.root), ("witnesses", [{"invocation": "?"}])]:
            item = self.anchors[1]
            with patch.dict(item if field == "getblockhash" else item["getstateroot"], {field: value}):
                self.records.write_text(json.dumps(self.anchors))
                with self.assertRaises(ValueError):
                    self.run_fake()
        self.records.write_text(json.dumps(self.anchors[:1]))
        with self.assertRaises(ValueError):
            self.run_fake()
        self.records.write_text(json.dumps(self.anchors))
        self.args[self.args.index(self.pin)] = "ff" * 32
        with self.assertRaises(ValueError):
            self.run_fake()
        self.assertFalse(self.processes)
        self.check_cleanup()

    def test_both_success_heights_are_required_on_the_right_lines(self):
        for bad in [b"height=16\n", LOG.splitlines()[0], LOG.replace(b"v3", b"v2"),
                    LOG.replace(b"tip_height", b"other_height"), LOG + LOG,
                    LEGACY.replace(b"final_height=16", b"final_height=15"),
                    LEGACY.replace(b"start_height=0", b""), LEGACY + LEGACY]:
            with self.assertRaises(ValueError):
                bench.check_log(io.BytesIO(bad), 16)

    def test_old_and_new_summaries_ignore_separate_shutdown_line(self):
        for log in [LEGACY, LOG]:
            bench.check_log(io.BytesIO(log), 16)

    @unittest.skipUnless(sys.platform == "linux", "Linux process and disk accounting")
    def test_per_child_rss_exit_and_allocated_blocks(self):
        with tempfile.TemporaryFile(dir=self.base) as log:
            code, duration, rss = bench.measure([sys.executable, "-c", "raise SystemExit(9)"],
                                                self.base, {}, log)
        self.assertEqual(code, 9)
        self.assertGreater(duration, 0)
        self.assertGreater(rss, 0)
        data = self.work / "mdbx.dat"
        data.write_bytes(b"data")
        self.assertEqual(bench.allocation(self.work),
                         (2, 512 * (data.stat().st_blocks + self.saved.stat().st_blocks)))


if __name__ == "__main__":
    unittest.main()
