"""Exercise the offline campaign from the shell entry point, using local test programs."""

import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest

try:
    import tomllib
except ImportError:
    tomllib = None

ROOT = Path(__file__).resolve().parents[2]
WRAPPER = ROOT / "scripts/mainnet-full-validation.sh"


class ValidationConfig(unittest.TestCase):
    @unittest.skipUnless(tomllib, "requires Python 3.11+")
    def test_default_mainnet_validation_profile_is_shipped(self):
        path = "config/mainnet-full-validation.toml"
        self.assertIn(path, WRAPPER.read_text(encoding="utf-8"))
        profile = ROOT / path
        self.assertTrue(profile.is_file(), "missing default mainnet validation profile")
        node = tomllib.loads(profile.read_text(encoding="utf-8"))
        self.assertEqual(node["storage"]["backend"], "mdbx")
        self.assertEqual(Path(node["storage"]["path"]), Path("data/mainnet-full-validation"))
        self.assertEqual(node["p2p"]["seed_nodes"], [])
        self.assertEqual(node["p2p"]["listen_address"], "127.0.0.1")
        self.assertEqual(node["rpc"]["bind_address"], "127.0.0.1")
        self.assertTrue(node["state_service"]["enabled"])
        self.assertFalse(node["fast_sync"]["auto"])


@unittest.skipUnless(os.name == "posix" and shutil.which("bash"), "requires POSIX Bash")
class CampaignWrapper(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)
        (self.root / "scripts").mkdir()
        self.wrapper = self.root / "scripts" / WRAPPER.name
        self.wrapper.write_text(WRAPPER.read_text(encoding="utf-8"), encoding="utf-8")
        helper = WRAPPER.with_name("mainnet_validation_files.py")
        if helper.exists():
            shutil.copy(helper, self.wrapper.parent / helper.name)
        (self.root / "config").mkdir()
        (self.root / "config/mainnet-full-validation.toml").write_text('[storage]\npath="store"\n')
        (self.root / "chain.acc").write_bytes(struct.pack("<II", 0, 201) + b"fixture")
        (self.root / "roots.jsonl").write_text(json.dumps({"height": 0}) + "\n")
        self.store = self.root / "test data"
        self.store.mkdir()
        self.program("neo-node", """printf '%s\\n' "$@" > node.args
printf 'imported' > "test data/mdbx.dat"
printf '{"message":"acc import summary","final_height":200}\\n' """)
        self.program("verifier", "printf '%s\\n' \"$@\" > verifier.args\nexit \"$RUN_STATUS\"")
        # The actual report parser and its evidence checks have a separate test suite.
        self.program("python3", """case "$1" in
  -I) exec "$REAL_PY" "$@" ;;
  scripts/download_reference_roots.py)
    printf '%s\\n' "$@" > roots.args
    exit "$CHECK_STATUS" ;;
  scripts/mainnet_gate_report.py)
    if [ "$2" = "--gate-only" ]; then exit "$GATE_STATUS"; fi
    printf '%s\\n' "$@" > report.args
    exit "$REPORT_STATUS" ;;
  *) exit 94 ;;
esac""")

    def program(self, name, body):
        prog = self.root / name
        prog.write_text("#!/bin/sh\n" + body + "\n")
        prog.chmod(0o700)

    def invoke(self, step="campaign", **changes):
        env = dict(
            PATH=f"{self.root}:{os.defpath}", REAL_PY=sys.executable, ACC_FILE="chain.acc",
            NEO_NODE_BIN=str(self.root / "neo-node"),
            NEO_STATE_VERIFIER_BIN=str(self.root / "verifier"),
            REFERENCE_FILE="roots.jsonl", DATA_DIR="test data",
            CAMPAIGN_END="100", CHECK_STATUS="0", RUN_STATUS="0",
            GATE_STATUS="0", REPORT_STATUS="0",
        )
        env.update(changes)
        return subprocess.run(["bash", self.wrapper, step], cwd=self.root, env=env,
                              capture_output=True, text=True, timeout=5)

    def args(self, name):
        return (self.root / f"{name}.args").read_text().splitlines()

    def value(self, name, flag):
        args = self.args(name)
        self.assertEqual(args.count(flag), 1, args)
        return args[args.index(flag) + 1]

    def test_import_uses_the_same_data_directory_as_its_completion_marker(self):
        result = self.invoke("import")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.value("node", "--storage"), "test data")
        self.assertTrue((self.store / ".import-complete").is_file())

    def test_campaign_uses_native_offline_reference_checks_in_an_isolated_store(self):
        first = self.invoke(CAMPAIGN_START="50")
        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertFalse((self.root / "node.args").exists(), "ordinary importer was called")
        self.assertEqual(self.value("roots", "--start"), "0")
        self.assertEqual(self.value("verifier", "--offline-package"), "chain.acc")
        self.assertEqual(self.value("verifier", "--reference-roots"), "roots.jsonl")
        self.assertEqual(self.value("verifier", "--end"), "100")
        self.assertEqual(self.value("verifier", "--execution-mode"), "canonical")
        self.assertEqual(self.value("report", "--range-start"), "50")
        run = self.root / self.value("report", "--offline-run")
        self.assertEqual(run.parent, self.store)
        self.assertEqual(self.root / self.value("verifier", "--data-path"), run / "store")
        self.assertEqual(self.root / self.value("verifier", "--audit-path"), run / "verified.jsonl")
        self.assertTrue((self.store / ".campaign-complete").is_file())
        second = self.invoke()
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertNotEqual(run, self.root / self.value("report", "--offline-run"))

    def test_rejected_gate_and_verifier_failure_leave_normal_import_untouched(self):
        normal = self.store / ".import-complete"
        good = self.store / ".campaign-complete"
        normal.write_text("prior import")
        good.write_text("prior campaign")
        result = self.invoke(CHECK_STATUS="1", GATE_STATUS="1", REPORT_STATUS="1")
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse((self.root / "verifier.args").exists())
        self.assertFalse((self.root / "node.args").exists())
        self.assertFalse(good.exists())
        self.assertTrue((self.store / ".campaign-aborted").is_file())
        self.assertEqual(normal.read_text(), "prior import")
        result = self.invoke(RUN_STATUS="17", REPORT_STATUS="1")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.value("report", "--import-exit-code"), "17")
        self.assertFalse(good.exists())
        self.assertEqual(normal.read_text(), "prior import")

    def test_invalid_stop_cannot_trigger_an_unbounded_import(self):
        for step in ("import", "all", "campaign"):
            for value in ("-1", "bad", "4294967296", ""):
                result = self.invoke(step, NEO_IMPORT_STOP_HEIGHT=value)
                self.assertFalse((self.root / "node.args").exists(), "invalid stop started import")
                self.assertFalse((self.root / "verifier.args").exists(), "invalid stop started replay")
                self.assertNotEqual(result.returncode, 0, (step, value))
                self.assertIn("NEO_IMPORT_STOP_HEIGHT", result.stderr)

    def test_partial_height_stays_visible_only_until_import_completes(self):
        self.program("neo-node", """printf 'imported' > "test data/mdbx.dat"
printf '{"message":"acc import summary","final_height":%s}\\n' "${NEO_IMPORT_STOP_HEIGHT:-200}" """)
        first = self.invoke("import", NEO_IMPORT_STOP_HEIGHT="100")
        self.assertEqual(first.returncode, 0, first.stderr)
        partial = self.store / ".import-partial"
        self.assertIn("height=100", partial.read_text())
        self.assertIn("height=100", self.invoke("height").stdout)
        self.assertEqual(self.invoke("import").returncode, 0)
        self.assertFalse(partial.exists())
        self.assertIn("height=200", self.invoke("height").stdout)

    def test_rpc_tip_is_the_last_height_not_the_block_count(self):
        # Execute the shell's embedded Python against an in-memory HTTP response.
        # Neither the test nor the script is allowed to contact the network.
        self.program("python3", """exec "$REAL_PY" -I -B -c '
import io, os, sys, urllib.request
def respond(*args, **kwargs):
    return io.BytesIO(("{\\"jsonrpc\\":\\"2.0\\",\\"id\\":1,\\"result\\":" + os.environ["COUNT"] + "}").encode())
urllib.request.urlopen = respond
exec(sys.stdin.read())
' "$2" """)
        for count, tip in ((201, 200), (1, 0), (4294967296, 4294967295)):
            result = self.invoke("height", COUNT=str(count))
            self.assertIn(f"RPC tip = {tip}\n", result.stdout)
        for count in ("true", "0", "-1", "4294967297", "null", "10.0"):
            with self.subTest(count=count):
                self.assertNotIn("RPC tip =", self.invoke("height", COUNT=count).stdout)

    def test_bounded_campaign_cannot_publish_a_full_completion_marker(self):
        result = self.invoke(NEO_IMPORT_STOP_HEIGHT="12", REPORT_STATUS="1")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.value("verifier", "--end"), "12")
        self.assertEqual(self.value("report", "--range-end"), "100")
        self.assertFalse((self.store / ".campaign-complete").exists())


if __name__ == "__main__":
    unittest.main()
