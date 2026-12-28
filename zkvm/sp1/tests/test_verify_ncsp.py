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
        self.policy = self.base / "node policy.json"
        self.write = ["--write-node-policy", str(self.policy)]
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
        node_args = ["--ncsp-package-sha256", self.sha]
        if "--write-node-policy" in flags:
            node_args.extend(["--trust-ncsp-indexes", "--trusted-state-root", "6:" + self.root,
                              "--ncsp-policy", str(self.policy)])
            self.assertIn("NEO_NCSP_SP1_HOST", stderr.getvalue())
            self.assertIn("absolute", stderr.getvalue())
            self.assertIn("NEO_NCSP_ML_DSA_PUBKEY", stderr.getvalue())
            self.assertIn("NEO_NCSP_STATE_ROOT_RPC", stderr.getvalue())
            self.assertNotIn(self.key, stderr.getvalue())
            self.assertNotIn(json.dumps(str(self.base / "host")), stdout.getvalue())
        else:
            self.assertEqual(stderr.getvalue(), "")
            self.assertFalse(self.policy.exists())
        self.stderr = stderr.getvalue()
        self.assertEqual(result["node_args"], node_args)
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

    def test_node_policy_single_uses_only_local_inputs_and_verified_fields(self):
        (self.base / "host").write_bytes(b"local verifier")
        self.report.update(host="ignored", proof="ignored", verifier_sha256=self.digest)
        self.report["operator_key_sha256"] = self.report["operator_key_sha256"].upper()
        self.call(self.one + self.write, True)
        self.assertIn("StateValidator witness", self.stderr)
        self.assertEqual(json.loads(self.policy.read_bytes()), {
            "schema": "neo-rs.ncsp.policy.v1", "root_authority": "state_validator",
            "network": 123, "genesis": self.genesis, "height": 6,
            "block_hash": self.block, "state_root": self.root, "package_sha256": self.sha,
            "operator_key_sha256": hashlib.sha256(bytes.fromhex(self.key)).hexdigest(),
            "expected_indexes": {},
            "sp1": {"verifier_sha256": hashlib.sha256(b"local verifier").hexdigest(),
                    "expected_vkey": self.vkey, "proof": str(self.base / "full.proof")},
        })

    def test_node_policy_shards_only_pin_explicit_indexes_and_warn_for_local_checkpoint(self):
        self.index_pins = ["tokens_tracker=" + self.digest]
        self.report["history"].update(tokens_tracker={}, application_logs={})
        self.report["checks"]["indexes_matched"] = ["tokens_tracker"]
        self.call(self.many + self.write + ["--expect-index", "tokens_tracker=" + self.digest.upper(),
                                           "--root-authority", "pinned_checkpoint"], True)
        p = json.loads(self.policy.read_bytes())
        self.assertEqual(p["root_authority"], "pinned_checkpoint")
        self.assertEqual(p["expected_indexes"], {"tokens_tracker": self.digest})
        self.assertEqual(p["sp1"], {"verifier_sha256": self.sha, "expected_vkey": self.vkey,
                                    "proofs": str(self.parts), "rows_per_shard": 2})
        for word in ("independent", "replay", "height", "block hash", "state root", "ZKP",
                     "two distinct RPC hosts"):
            self.assertIn(word, self.stderr)

    def test_node_policy_default_shard_limit_and_explicit_validator(self):
        self.many[-1] = "8192"
        self.call(self.many[:2] + self.write + ["--root-authority", "state_validator"], True)
        p = json.loads(self.policy.read_bytes())
        self.assertEqual(p["root_authority"], "state_validator")
        self.assertEqual(p["sp1"]["rows_per_shard"], 8192)
        self.assertEqual(p["expected_indexes"], {})

    def test_node_policy_relative_paths_are_persisted_as_absolute(self):
        self.addCleanup(os.chdir, Path.cwd())
        os.chdir(self.base)
        self.policy = Path.cwd() / self.policy.name
        self.one[1] = str(Path.cwd() / "full.proof")
        self.call(["--proof", "full.proof", "--write-node-policy", self.policy.name], True)
        self.assertEqual(json.loads(self.policy.read_bytes())["sp1"]["proof"], self.one[1])

    def test_root_authority_only_applies_to_explicit_node_policy(self):
        for authority in ("state_validator", "pinned_checkpoint"):
            self.call(self.one + ["--root-authority", authority])
            self.assertFalse(self.calls)
        self.call(self.one + self.write + ["--root-authority", "other"])
        self.assertFalse(self.calls)
        self.assertFalse(self.policy.exists())

    def test_node_policy_requires_complete_success(self):
        for tool, key, value, flags, count in (
                (self.report, "genesis", self.block, self.one, 1),
                (self.single, "verified", False, self.one, 2),
                (self.shards, "verified_shards", 1, self.many, 2),
                (self.shards, "native_rows", 1, self.many, 2)):
            with self.subTest(key=key), patch.dict(tool, {key: value}):
                self.call(flags + self.write)
                self.assertEqual(len(self.calls), count)
                self.assertFalse(self.policy.exists())

    def test_node_policy_does_not_replace_existing_or_concurrently_created_file(self):
        self.policy.write_bytes(b"previous policy")
        self.call(self.one + self.write)
        self.assertFalse(self.calls)
        self.assertEqual(self.policy.read_bytes(), b"previous policy")
        self.policy = self.base / "other policy.json"
        child = self.child

        def create_during_verification(command, **kwargs):
            result = child(command, **kwargs)
            if command[0] == self.base / "host":
                self.policy.write_bytes(b"another writer")
            return result

        with patch.object(self, "child", create_during_verification):
            self.call(self.one + ["--write-node-policy", str(self.policy)])
        self.assertEqual(len(self.calls), 2)
        self.assertEqual(self.policy.read_bytes(), b"another writer")

    def test_node_policy_rejects_changed_verifier(self):
        child = self.child

        def replace_host(command, **kwargs):
            result = child(command, **kwargs)
            if command[0] == self.base / "host":
                (self.base / "host").write_bytes(b"different verifier")
            return result

        with patch.object(self, "child", replace_host):
            self.call(self.many + self.write)
        self.assertEqual(len(self.calls), 2)
        self.assertFalse(self.policy.exists())

    def test_node_policy_rejects_stale_extra_proof_but_legacy_host_scan_is_unchanged(self):
        (self.parts / "old.proof").write_bytes(b"old plan")
        self.call(self.many, True)
        self.call(self.many + self.write)
        self.assertFalse(self.calls)
        self.assertFalse(self.policy.exists())

    def test_node_policy_cannot_itself_add_a_proof_to_the_directory(self):
        target = self.parts / "policy.proof"
        self.call(self.many + ["--write-node-policy", str(target)])
        self.assertFalse(self.calls)
        self.assertFalse(target.exists())

    def test_node_policy_requires_exact_shard_count_and_row_coverage(self):
        (self.parts / "notes.txt").write_bytes(b"not a proof")
        self.many[-1] = "1"  # Two files cannot cover three rows at one row per shard.
        self.call(self.many + self.write)
        self.assertEqual(len(self.calls), 1)
        self.many[-1] = "2"
        (self.parts / "part-000002.proof").write_bytes(b"not in the verified plan")
        self.call(self.many + self.write)
        self.assertEqual(len(self.calls), 2)
        self.assertFalse(self.policy.exists())

    def test_node_policy_rejects_empty_files_and_gaps_before_inspection(self):
        for path, mode in [(Path(self.one[1]), self.one),
                           (self.parts / "part-000000.proof", self.many)]:
            path.write_bytes(b"")
            self.call(mode + self.write)
            self.assertFalse(self.calls)
        (self.parts / "part-000000.proof").unlink()
        self.call(self.many + self.write)
        self.assertFalse(self.calls)
        self.assertFalse(self.policy.exists())

    def test_node_policy_rejects_symlink_at_proof_file(self):
        link = self.parts / "part-000000.proof"
        link.unlink()
        try:
            link.symlink_to(self.one[1])
        except OSError as exc:
            self.skipTest(f"cannot create test symlink: {exc}")
        for flags in (["--proof", str(link)], self.many):
            self.call(flags + self.write)
            self.assertFalse(self.calls)
        self.assertFalse(self.policy.exists())

    def test_node_policy_rechecks_proofs_before_publication(self):
        child = self.child

        def truncate_proof(command, **kwargs):
            result = child(command, **kwargs)
            if command[0] == self.base / "host":
                (self.parts / "part-000000.proof").write_bytes(b"")
            return result

        with patch.object(self, "child", truncate_proof):
            self.call(self.many + self.write)
        self.assertEqual(len(self.calls), 2)
        self.assertFalse(self.policy.exists())

    def test_node_policy_size_limits_are_inclusive(self):
        self.assertEqual((verify.MAX_PROOF, verify.MAX_VERIFIER, verify.MAX_POLICY, verify.MAX_SHARDS),
                         (128 << 20, 512 << 20, 64 << 10, 131072))
        # Exercise both sides of the boundaries without creating large files.
        size = len(b"fixture")
        for limit, maximum, mode, calls in [("MAX_PROOF", size - 1, self.one, 0),
                                           ("MAX_PROOF", size - 1, self.many, 0),
                                           ("MAX_VERIFIER", size - 1, self.one, 0),
                                           ("MAX_SHARDS", 1, self.many, 0),
                                           ("MAX_POLICY", 1, self.many, 2)]:
            with self.subTest(limit=limit, mode=mode[0]), patch.object(verify, limit, maximum):
                self.call(mode + self.write)
                self.assertEqual(len(self.calls), calls)
                self.assertFalse(self.policy.exists())
        with patch.multiple(verify, MAX_PROOF=size, MAX_VERIFIER=size, MAX_SHARDS=2):
            self.call(self.many + self.write, True)
        length = self.policy.stat().st_size
        self.policy = self.base / "same size.json"
        with patch.object(verify, "MAX_POLICY", length):
            self.call(self.many + ["--write-node-policy", str(self.policy)], True)
        self.assertEqual(self.policy.stat().st_size, length)

    def test_node_policy_rejects_zero_digests(self):
        zero = "0" * 64
        for option, value in [("--package-sha256", zero), ("--expected-vkey", "0x" + zero),
                              ("--genesis", "0x" + zero), ("--block-hash", "0x" + zero),
                              ("--trusted-state-root", "6:0x" + zero),
                              ("--expect-index", "state_reads=" + zero)]:
            with self.subTest(option=option):
                self.call(self.one + [option, value] + self.write)
                self.assertFalse(self.calls)
        self.assertFalse(self.policy.exists())

    def test_node_policy_requires_the_importers_exact_host_verdict(self):
        for obj, mode, field, value in [(self.single, self.one, "setup_ms", True),
                                        (self.single, self.one, "verify_ms", 2**64),
                                        (self.shards, self.many, "extra", 1)]:
            with self.subTest(field=field), patch.dict(obj, {field: value}):
                self.call(mode + self.write)
                self.assertEqual(len(self.calls), 2)
                self.assertFalse(self.policy.exists())
        del self.single["setup_ms"]
        self.call(self.one + self.write)
        self.assertFalse(self.policy.exists())

    def test_node_policy_requires_canonical_verdict_key_only_for_import(self):
        self.anchors[-1] = self.common[-1] = "0x" + "ab" * 32
        self.single["vkey"] = "0x" + "AB" * 32
        self.call(self.one, True)
        self.call(self.one + self.write)
        self.assertEqual(len(self.calls), 2)
        self.assertFalse(self.policy.exists())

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
