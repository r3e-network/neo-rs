"""Exercise the sampled RPC wrapper offline, with a fake importer and Python CLI."""

import hashlib
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest
import zipfile


WRAPPER = Path(__file__).resolve().parents[1] / "mainnet-full-validation.sh"


@unittest.skipUnless(os.name == "posix" and shutil.which("bash"), "requires POSIX Bash")
class MainnetVerifyWrapperTests(unittest.TestCase):
    def invoke(self, step, **overrides):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            wrapper = root / "scripts" / WRAPPER.name
            wrapper.parent.mkdir()
            wrapper.write_text(WRAPPER.read_text(encoding="utf-8"), encoding="utf-8")
            # Allow all to reach the fake importer if the preflight is missing.
            helper = WRAPPER.with_name("mainnet_validation_files.py")
            if helper.exists():
                shutil.copy(helper, wrapper.parent / helper.name)
            (root / "config").mkdir()
            (root / "config/mainnet-full-validation.toml").write_text('[storage]\npath="store"\n')
            package = root / "chain.acc"
            package.write_bytes(struct.pack("<II", 0, 402) + b"fixture")
            with zipfile.ZipFile(root / "archive.zip", "w") as archive:
                archive.write(package, "chain.0.acc")
            checksum = hashlib.md5((root / "archive.zip").read_bytes(), usedforsecurity=False).hexdigest().upper()
            node = root / "neo-node"
            node.write_text("""#!/bin/sh
: > imported
printf 'imported' > "fixture data/mdbx.dat"
printf '{"message":"acc import summary","final_height":401}\\n'
""")
            node.chmod(0o700)
            python = root / "python3"
            python.write_text("""#!/bin/sh
if [ "$1" = "-I" ]; then exec "$REAL_PY" "$@"; fi
if [ "$1" = "-" ]; then
    : > rpc
    echo "$LOCAL_TIP"
    exit 0
fi
printf '%s\\n' "$@" > verifier.args
exit "$VERIFIER_STATUS"
""")
            python.chmod(0o700)
            env = dict(PATH=f"{root}:{os.defpath}", NEO_NODE_BIN=str(node),
                       ACC_ZIP="archive.zip", ACC_FILE="chain.acc", ACC_MD5_EXPECTED=checksum,
                       REAL_PY=sys.executable, LOCAL_TIP="401",
                       RPC_URL="local-fixture", REFERENCE_URL="first-fixture,second-fixture",
                       DATA_DIR="fixture data", VERIFIER_STATUS="0")
            env.update(overrides)
            result = subprocess.run(["bash", wrapper, step, "--no-start-node"], cwd=root, env=env,
                                    capture_output=True, text=True, timeout=5)
            record = root / "verifier.args"
            args = record.read_text().splitlines() if record.exists() else []
            return result, args, (root / "imported").exists(), (root / "rpc").exists()

    def assert_verifier(self, args, stride, parallel, start="0", end="13141249"):
        self.assertEqual(args[0], "scripts/mainnet-full-verify.py")
        options = dict(zip(args[1::2], args[2::2]))
        self.assertEqual(len(args), 1 + 2 * len(options), args)
        self.assertEqual(options, {
            "--local": "local-fixture", "--reference": "first-fixture,second-fixture",
            "--start": start, "--end": end, "--stride": stride, "--parallel": parallel,
            "--checkpoint": "fixture data/verify-checkpoint.json", "--report-dir": "outputs",
        })

    def test_verify_defaults_to_sampling(self):
        result, args, imported, rpc = self.invoke("verify")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(imported or rpc)
        self.assert_verifier(args, "100", "32")

    def test_sqlite_progress_path_is_optional_and_preserves_spaces(self):
        result, args, _, _ = self.invoke("verify", VERIFY_CHECKPOINT_DB="archive data/roots.sqlite")
        self.assertEqual(result.returncode, 0, result.stderr)
        options = dict(zip(args[1::2], args[2::2]))
        self.assertEqual(options.get("--checkpoint-db"), "archive data/roots.sqlite")
        self.assertNotIn("--checkpoint", options)
        result, args, imported, rpc = self.invoke("all", VERIFY_CHECKPOINT_DB="")
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(imported or args or rpc)
        self.assertIn("VERIFY_CHECKPOINT_DB", result.stderr)

    def test_all_forwards_the_sample_range_and_max_workers(self):
        result, args, imported, rpc = self.invoke(
            "all", VERIFY_START="11", VERIFY_END="400", VERIFY_STRIDE="125", VERIFY_PARALLEL="40"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(imported and rpc)
        self.assert_verifier(args, "125", "40", "11", "400")

    def test_all_refuses_an_unsampled_endpoint_past_the_local_tip(self):
        result, args, imported, rpc = self.invoke("all", VERIFY_END="401", LOCAL_TIP="400")
        self.assertTrue(imported and rpc)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(args)
        self.assertIn("VERIFY_END", result.stderr)

    def test_minimum_values_preserve_verifier_failure(self):
        result, args, _, _ = self.invoke(
            "verify", VERIFY_STRIDE="100", VERIFY_PARALLEL="1", VERIFIER_STATUS="17"
        )
        self.assertEqual(result.returncode, 17)
        self.assert_verifier(args, "100", "1")

    def test_rejects_invalid_options_before_calling_python(self):
        for key, values in (("VERIFY_STRIDE", ("", "-1", "0", "99", "100.5", "10+90")),
                            ("VERIFY_PARALLEL", ("", "-1", "0", "41", "2.5", "2+3"))):
            for value in values:
                with self.subTest(key=key, value=value):
                    result, args, _, rpc = self.invoke("verify", **{key: value})
                    self.assertFalse(args or rpc)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(key, result.stderr)

    def test_invalid_all_does_not_import_or_probe_rpc(self):
        for key, value in (("VERIFY_STRIDE", "99"), ("VERIFY_PARALLEL", "41")):
            with self.subTest(key=key):
                result, args, imported, rpc = self.invoke("all", **{key: value})
                self.assertFalse(imported, "import ran before verify option validation")
                self.assertFalse(args or rpc)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(key, result.stderr)

    def test_blank_reference_does_not_reenable_public_defaults(self):
        for value in ("", "   ", " , , "):
            with self.subTest(value=value):
                result, args, imported, rpc = self.invoke("all", REFERENCE_URL=value)
                self.assertFalse(imported or args or rpc, "empty reference initiated work")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("REFERENCE_URL", result.stderr)

    def test_invalid_range_prevents_opening_import_and_rpc(self):
        for key, value in (("VERIFY_START", "-1"), ("VERIFY_END", ""),
                           ("VERIFY_END", "4294967296"), ("VERIFY_START", "13141250"),
                           ("VERIFY_END", "9" * 80)):
            with self.subTest(key=key, value=value):
                result, args, imported, rpc = self.invoke("all", **{key: value})
                self.assertFalse(imported or args or rpc, "bad range initiated work")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(key, result.stderr)

    def test_wrapper_omits_endpoint_queries_from_logs(self):
        result, args, _, _ = self.invoke(
            "verify", RPC_URL="http://localhost/?routing=local-only-value",
            REFERENCE_URL="https://reference.invalid/?routing=ref-only-value",
        )
        self.assertEqual(result.returncode, 0)
        self.assertTrue(args)
        for value in ("local-only-value", "ref-only-value"):
            self.assertNotIn(value, result.stdout + result.stderr)

    def test_unrelated_step_ignores_sample_options(self):
        result, args, imported, rpc = self.invoke("unzip", VERIFY_STRIDE="1", VERIFY_PARALLEL="0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(imported or rpc or args)


if __name__ == "__main__":
    unittest.main()
