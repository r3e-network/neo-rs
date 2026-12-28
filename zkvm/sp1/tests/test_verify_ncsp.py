"""Offline CLI contract tests. No SP1 runtime, node, keys or network needed."""
import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import struct
import subprocess
import tempfile
import unittest
from unittest.mock import patch


spec = importlib.util.spec_from_file_location("verify_ncsp", Path(__file__).parents[1] / "verify_ncsp.py")
verify = importlib.util.module_from_spec(spec)
spec.loader.exec_module(verify)


class VerifyNcsp(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.base = Path(tmp.name).absolute()
        self.parts = self.base / "parts"
        self.parts.mkdir()
        for name in ["node", "host", "archive", "archive.sig", "full.proof",
                     "parts/part-000000.proof", "parts/part-000001.proof"]:
            (self.base / name).write_bytes(b"fixture")
        self.key = "ab" * 1952
        (self.base / "public").write_bytes((self.key + "\r\n").encode())
        self.sha = hashlib.sha256(b"fixture").hexdigest()
        self.snapshot_id = "42" * 32
        self.vkey = "0x" + "17" * 32
        genesis, block, root = [bytes(range(n, n + 32)) for n in [1, 34, 67]]
        self.genesis, self.block, self.root = ["0x" + h[::-1].hex() for h in [genesis, block, root]]
        self.header = (b"NCSR\x01\0\0\0" + struct.pack("<I", 123) + genesis
                       + struct.pack("<I", 6) + block + root + struct.pack("<Q", 3))
        self.digest = "f0" * 32
        self.journal = (b"NCSJ" + self.header[4:]).hex() + self.digest
        self.report = {
            "schema": "neo-rs.ncsp.inspect.v1", "package_sha256": self.sha, "snapshot_id": self.snapshot_id,
            "operator_key_sha256": hashlib.sha256(bytes.fromhex(self.key)).hexdigest(),
            "checks": {"records_checked": True, "operator_signature": "ML-DSA-65",
                       "proof_verified": False, "state_root_verified": False,
                       "archive_links_checked": False, "ledger_checked": False, "execution_replayed": False},
            "genesis": self.genesis,
            "history": {"version": 4, "network": 123, "height": 6,
                        "block_hash": self.block, "state_root": self.root},
            "contract_state": {"rows": 3, "sha256": self.digest, "journal": self.journal},
            "sections": [{"tag": n, "rows": 8, "sha256": self.digest} for n in range(8, 12)],
        }
        self.single = {"scope": "contract_state_only", "verified": True, "vkey": self.vkey,
                       "journal": self.journal, "verify_ms": 3, "setup_ms": 1}
        self.shards = {"scope": "contract_state_only", "verified": True, "vkey": self.vkey,
                       "root_checked": True, "height": 6, "state_root": self.root, "state_sha256": self.digest,
                       "rows": 3, "proven_rows": 3, "native_rows": 0, "generated_shards": 0,
                       "verified_shards": 2, "shards": 2}
        self.anchors = ["--network", "123", "--genesis", self.genesis, "--block-hash", self.block,
                        "--trusted-state-root", "6:" + self.root, "--expected-vkey", self.vkey]
        self.common = ["--node", str(self.base / "node"), "--host", str(self.base / "host"),
                       "--operator-key", str(self.base / "public"), "--package", str(self.base / "archive"),
                       "--package-sha256", self.sha.upper(), "--expect-id", self.snapshot_id, *self.anchors]
        self.one = ["--proof", str(self.base / "full.proof")]
        self.many = ["--proofs", str(self.parts), "--rows-per-shard", "2"]
        self.calls = []
        self.index_pins = []
        self.child_error = (None, None)

    def child(self, command, **options):
        args = list(map(str, command))
        work = Path(options["cwd"])
        self.calls.append((work, args))
        self.assertFalse(options.get("shell"))
        self.assertNotIn("SECRET_FIXTURE", options["env"])
        self.assertNotIn("NEO_IMPORT_ACC", options["env"])
        self.assertEqual(options["stdin"], subprocess.DEVNULL)
        if args[0] == str(self.base / "node"):
            self.assertEqual(args[1:3], ["ncsp", "inspect"])
            pairs = list(zip(args[3::2], args[4::2]))
            self.assertCountEqual([v for k, v in pairs if k == "--expect-index"], self.index_pins)
            opts = {k: v for k, v in pairs if k != "--expect-index"}
            self.assertEqual(opts.pop("--package"), str(self.base / "archive"))
            self.assertEqual(opts.pop("--pubkey"), self.key)
            self.assertEqual(opts.pop("--expect-sha256"), self.sha)
            if "--expect-id" in self.common:
                self.assertEqual(opts.pop("--expect-id"), self.snapshot_id)
            if "--state-stream" in opts:
                stream = Path(opts.pop("--state-stream"))
                self.assertEqual(stream.parent, work)
                stream.write_bytes(self.header + b"rows consumed by host")
            self.assertFalse(opts)
            out = self.report
        else:
            self.assertEqual(args[0], str(self.base / "host"))
            sharded = args[1] == "shards"
            start = 3 if sharded else 2
            self.assertEqual(args[1:start], ["shards", "verify"] if sharded else ["verify"])
            opts = dict(zip(args[start::2], args[start + 1::2]))
            report = Path(opts.pop("--report"))
            self.assertEqual(report.parent, work)
            self.assertEqual(json.loads(report.read_bytes()), self.report)
            if sharded:
                self.assertEqual(Path(opts.pop("--stream")).read_bytes()[:120], self.header)
            expected = self.anchors + (self.many if sharded else self.one)
            self.assertEqual(opts, dict(zip(expected[::2], expected[1::2])))
            out = self.shards if sharded else self.single
        raw = json.dumps(out).encode()
        tool, failure = self.child_error
        if tool != args[0]:
            failure = None
        if failure == "duplicate":
            raw = json.dumps({next(iter(out)): False}).encode()[:-1] + b"," + raw[1:]
        elif failure == "extra":
            raw += b"\n{}"
        return subprocess.CompletedProcess(args, int(failure == "exit"), raw, b"private detail")

    def call(self, flags, success=False):
        self.calls.clear()
        stdout, stderr = io.StringIO(), io.StringIO()
        with patch.dict(os.environ, SECRET_FIXTURE="private detail", NEO_IMPORT_ACC="ignore"), \
                patch.object(verify.subprocess, "run", self.child), \
                contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            try:
                status = verify.main([*self.common, *flags])
            except SystemExit as e:
                status = e.code
        self.assertTrue(all(not path.exists() for path, _ in self.calls))
        self.assertNotIn("private detail", stderr.getvalue())
        if not success:
            self.assertNotEqual(status, 0)
            self.assertEqual(stdout.getvalue(), "")
            self.assertTrue(stderr.getvalue())
            return
        self.assertEqual(status, 0, stderr.getvalue())
        self.assertEqual(len(self.calls), 2)
        self.assertEqual(len(stdout.getvalue().splitlines()), 1)
        result = json.loads(stdout.getvalue())
        self.assertEqual(result["schema"], "neo-rs.ncsp.verify.v1")
        self.assertEqual(result["scope"], "contract_state_only")
        self.assertIs(result["verified"], True)
        self.assertEqual(result["node_args"], ["--ncsp-package-sha256", self.sha])
        self.assertEqual(result["proven_rows"], self.report["contract_state"]["rows"])
        self.assertEqual(result["state_sha256"], self.digest)
        self.assertTrue(result["limitations"])
        self.assertNotIn(self.key, stdout.getvalue())
        return result

    def test_complete_proofs_and_cleanup(self):
        single = self.call(self.one, True)
        self.assertEqual(single["mode"], "single")
        self.assertIsNone(single["verified_shards"])
        del self.common[10:12]  # Optional logical ID.
        many = self.call(self.many, True)
        self.assertEqual((many["mode"], many["verified_shards"]), ("shards", 2))
        self.assertEqual(single["snapshot_id"], many["snapshot_id"])
        for result in (single, many):
            self.assertNotIn("matched_indexes", result)

    def test_expected_indexes_are_matched_separately_from_the_proof(self):
        expected = {}
        flags = []
        for i, name in enumerate(("application_logs", "tokens_tracker", "state_reads"), 1):
            value = ("a" + str(i)) * 32
            expected[name] = {"rows": i, "sha256": value}
            self.report["sections"][i].update(expected[name])
            self.report["history"][name] = {}
            self.index_pins.append(name + "=" + value)
            flags[:0] = ["--expect-index", name + "=" + value.upper()]
        self.report["checks"]["indexes_matched"] = list(expected)
        for mode in (self.one, self.many):
            with self.subTest(mode=mode[0]):
                out = self.call(mode + flags, True)
                self.assertEqual(out["matched_indexes"], expected)
                self.assertIn("history_logs_and_indexes_not_proven", out["limitations"])
        with patch.dict(self.report["checks"], indexes_matched=list(reversed(expected))):
            self.call(self.one + flags)
            self.assertEqual(len(self.calls), 1)
        self.single["verified"] = False
        self.call(self.one + flags)
        self.assertEqual(len(self.calls), 2)

    def test_expected_index_requires_its_own_nonempty_section_and_inspection(self):
        name = "tokens_tracker"
        self.index_pins = [name + "=" + self.digest]
        flags = self.one + ["--expect-index", self.index_pins[0]]
        history, checks = self.report["history"], self.report["checks"]
        section = self.report["sections"][2]
        history[name] = {}
        checks["indexes_matched"] = [name]
        self.report["sections"][3]["rows"] = 0  # Unrequested, absent index.
        for target, key, value in [
            (section, "tag", 9), (section, "rows", 0), (section, "rows", True),
            (section, "rows", 2**64), (section, "sha256", self.sha),
            (history, name, None), (history, name, []),
            (checks, "indexes_matched", []), (checks, "indexes_matched", name),
            (checks, "indexes_matched", [name, name]),
            (checks, "indexes_matched", ["application_logs", name]),
        ]:
            with self.subTest(key=key, value=value), patch.dict(target, {key: value}):
                self.call(flags)
                self.assertEqual(len(self.calls), 1)
        for target, key in [(checks, "indexes_matched"), (history, name)]:
            with self.subTest(missing=key), patch.dict(target):
                del target[key]
                self.call(flags)
                self.assertEqual(len(self.calls), 1)
        result = self.call(flags, True)
        self.assertEqual(result["matched_indexes"], {name: {"rows": 8, "sha256": self.digest}})

    def test_invalid_or_duplicate_index_fails_before_inspection(self):
        prefix = "state_reads="
        valid = prefix + self.digest
        for bad in ["", "state_reads", "State_Reads=" + self.digest, "chain=" + self.digest,
                    prefix + "0x" + self.digest, valid[:-1], valid + "0", valid[:-1] + "g",
                    valid + " ", valid + "=extra"]:
            with self.subTest(bad=bad):
                self.call(self.one + ["--expect-index", bad])
                self.assertFalse(self.calls)
        for repeat in (valid, prefix + self.sha):
            self.call(self.one + ["--expect-index", valid, "--expect-index", repeat])
            self.assertFalse(self.calls)

    def test_large_state_without_single_frame_journal_requires_all_shards(self):
        self.header = self.header[:112] + struct.pack("<Q", 8193)
        self.report["sections"][0]["rows"] = 8300
        self.report["contract_state"].update(rows=8193, journal=None)
        self.shards.update(rows=8193, proven_rows=8193)
        self.call(self.one)
        self.assertEqual(len(self.calls), 1)
        self.many[-1] = "8192"
        self.assertEqual(self.call(self.many[:2], True)["rows_per_shard"], 8192)
        self.header = self.header[:112] + struct.pack("<Q", 8192)
        self.call(self.many[:2])
        self.assertEqual(len(self.calls), 1)

    def test_reject_wrong_or_unbound_inspection_before_host(self):
        for key, value in [("schema", "wrong"), ("snapshot_id", "00" * 32),
                           ("package_sha256", self.snapshot_id), ("operator_key_sha256", self.snapshot_id),
                           ("checks.records_checked", 1), ("checks.proof_verified", True),
                           ("checks.operator_signature", "other"), ("history.version", 3),
                           ("history.height", 6.0), ("history.network", 124),
                           ("history.state_root", self.block), ("history.block_hash", self.root),
                           ("genesis", self.block), ("contract_state.rows", True),
                           ("contract_state.sha256", self.snapshot_id), ("contract_state.journal", None)]:
            field, _, sub = key.partition(".")
            with self.subTest(key=key), patch.dict(self.report[field] if sub else self.report,
                                                   {sub or field: value}):
                self.call(self.one)
                self.assertEqual(len(self.calls), 1)

    def test_reject_unverified_mixed_and_partial_results(self):
        for response, flags in [(self.single, self.one), (self.shards, self.many)]:
            for key, value in [("verified", 1), ("scope", "contract_state_shard_only"),
                               ("vkey", self.block), ("index", 0)]:
                with self.subTest(key=key), patch.dict(response, {key: value}):
                    self.call(flags)
        with patch.dict(self.single, {"journal": "00" * 152}):
            self.call(self.one)
        for key, value in [("root_checked", 1), ("proven_rows", 2), ("native_rows", 1),
                           ("height", 7), ("state_root", self.genesis), ("state_sha256", self.sha),
                           ("verified_shards", 1), ("generated_shards", 1), ("shards", 3)]:
            with self.subTest(key=key), patch.dict(self.shards, {key: value}):
                self.call(self.many)
        del self.shards["native_rows"]
        self.call(self.many)
        self.shards["native_rows"] = 0
        (self.parts / "part-000001.proof").unlink()
        self.call(self.many)

    def test_malformed_or_failed_command_never_emits_success(self):
        for tool in ["node", "host"]:
            for failure in ["extra", "duplicate", "exit"]:
                with self.subTest(tool=tool, failure=failure):
                    self.child_error = (str(self.base / tool), failure)
                    self.call(self.one)
                    self.assertEqual(len(self.calls), 1 if tool == "node" else 2)

    def test_arguments_and_operator_file(self):
        for flags in [[], self.one + self.many, self.one + ["--rows-per-shard", "2"],
                      self.many[:-1] + ["0"], self.many[:-1] + ["8193"], self.many + ["--native-rest"]]:
            self.call(flags)
            self.assertFalse(self.calls)
        for flag, value in [("--package-sha256", "a" * 63), ("--package-sha256", "0x" + self.sha),
                            ("--expected-vkey", "0xf"), ("--network", "4294967296"),
                            ("--trusted-state-root", "0:" + self.root)]:
            i = self.common.index(flag) + 1
            original, self.common[i] = self.common[i], value
            self.call(self.one)
            self.assertFalse(self.calls)
            self.common[i] = original
        (self.base / "public").write_text("not a public key")
        self.call(self.one)
        self.assertFalse(self.calls)


if __name__ == "__main__":
    unittest.main()
