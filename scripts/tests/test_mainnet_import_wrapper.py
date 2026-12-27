"""Exercise ordinary package extraction and import markers without networking."""
import hashlib
import os
from pathlib import Path
import shutil
import struct
import subprocess
import tempfile
import unittest
import zipfile


ROOT = Path(__file__).resolve().parents[2]


@unittest.skipUnless(os.name == "posix" and shutil.which("bash"), "requires POSIX Bash")
class ImportWrapper(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.work = Path(temp.name)
        scripts = self.work / "scripts"
        scripts.mkdir()
        for file in ("mainnet-full-validation.sh", "mainnet_validation_files.py"):
            path = ROOT / "scripts" / file
            if path.exists():
                shutil.copy(path, scripts / file)
        self.config = self.work / "test.toml"
        self.config.write_text('[storage]\npath="node data"\n')
        self.data = self.work / "node data"
        self.db = self.data / "mdbx.dat"
        self.done = self.data / ".import-complete"
        self.package = self.work / "input.acc"
        self.package.write_bytes(self.payload(100))
        self.archive = self.work / "input.zip"
        self.zip(self.package.read_bytes())
        stub = self.work / "node"
        stub.write_text("""#!/usr/bin/env python3
import json, os, struct, sys, tomllib
from pathlib import Path
args = sys.argv[1:]
def value(flag):
    return args[args.index(flag) + 1]
db = Path(value("--storage") if "--storage" in args else tomllib.loads(
    Path(value("--config")).read_text())["storage"]["path"])
db.mkdir(parents=True, exist_ok=True)
with Path("called").open("a") as out:
    print(db.name, file=out)
start, count = struct.unpack("<II", Path(value("--import-acc")).read_bytes()[:8])
tip = min(start + count - 1, int(os.environ.get("NEO_IMPORT_STOP_HEIGHT", 1000)))
(db / "mdbx.dat").write_text(str(tip))
if "SILENT" not in os.environ:
    print(json.dumps({"message": os.environ.get("MESSAGE", "completed .acc import"),
                      "final_height": tip}, separators=(",", ":")))
sys.exit(int(os.environ.get("STATUS", "0")))
""")
        stub.chmod(0o700)

    @staticmethod
    def payload(tip):
        return struct.pack("<II", 0, tip + 1) + b"fixture"

    def zip(self, payload):
        with zipfile.ZipFile(self.archive, "w") as archive:
            archive.writestr("chain.0.acc", payload)
        self.checksum = hashlib.md5(self.archive.read_bytes(), usedforsecurity=False).hexdigest().upper()

    def invoke(self, action, **changes):
        env = dict(PATH=os.defpath, CONFIG=self.config.name, NEO_NODE_BIN=str(self.work / "node"),
                   DATA_DIR=self.data.name, ACC_FILE=self.package.name, ACC_ZIP=self.archive.name,
                   ACC_MD5_EXPECTED=self.checksum)
        env.update(changes)
        return subprocess.run(["bash", "scripts/mainnet-full-validation.sh", action], cwd=self.work,
                              env=env, text=True, capture_output=True, timeout=10)

    def test_a_new_package_cannot_reuse_an_old_import_marker(self):
        self.assertEqual(self.invoke("import").returncode, 0)
        self.assertTrue(self.done.exists())
        self.assertEqual(self.db.read_text(), "100")
        self.assertIn("SKIP", self.invoke("import").stdout)
        self.package.write_bytes(self.payload(101))
        result = self.invoke("import")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.db.read_text(), "101", "replacement archive did not run")
        self.db.unlink()
        self.assertEqual(self.invoke("import").returncode, 0)
        self.assertEqual(self.db.read_text(), "101")
        self.assertEqual(len((self.work / "called").read_text().splitlines()), 3)

    def test_toml_storage_switch_cannot_skip_the_new_database(self):
        self.config.write_text('[storage]\npath="test database"\n')
        first = self.invoke("import", DATA_DIR="")
        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertTrue((self.work / "test database/mdbx.dat").exists())
        self.config.write_text('[storage]\npath="different database"\n')
        second = self.invoke("import", DATA_DIR="")
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertTrue((self.work / "different database/mdbx.dat").exists(), "new store skipped")
        for db in ("test database", "different database"):
            self.assertIn("height=100 ", (self.work / db / ".import-complete").read_text())

    def test_preexisting_acc_must_match_the_archive_payload(self):
        self.assertEqual(self.invoke("unzip").returncode, 0)
        original = self.package.read_bytes()
        self.zip(self.payload(101))
        self.assertNotEqual(self.invoke("unzip").returncode, 0, "stale extraction accepted")
        self.assertEqual(self.package.read_bytes(), original)
        self.package.unlink()
        self.assertEqual(self.invoke("unzip").returncode, 0)
        self.assertEqual(self.package.read_bytes(), self.payload(101))
        self.assertIn("SKIP", self.invoke("unzip").stdout)

    def test_zip_checksum_cache_requires_the_same_file(self):
        self.assertEqual(self.invoke("verify-acc").returncode, 0)
        self.assertIn("SKIP", self.invoke("verify-acc").stdout)
        previous = self.checksum
        size = self.archive.stat().st_size
        self.zip(self.payload(101))
        self.assertEqual(self.archive.stat().st_size, size)
        self.assertNotEqual(self.invoke("verify-acc", ACC_MD5_EXPECTED=previous).returncode, 0,
                            "same size hid a changed package")
        self.assertEqual(self.invoke("verify-acc").returncode, 0)

    def test_exit_zero_cannot_reuse_an_old_height_from_the_log(self):
        first = self.invoke("import", NEO_IMPORT_STOP_HEIGHT="70")
        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertFalse(self.done.exists())
        second = self.invoke("import", SILENT="yes")
        self.assertNotEqual(second.returncode, 0, "missing current summary was accepted")
        self.assertFalse(self.done.exists())
        self.assertIn("height=70 ", (self.data / ".import-partial").read_text())
        self.assertNotEqual(self.invoke("import", STATUS="12").returncode, 0)
        self.assertFalse(self.done.exists())
        self.assertEqual(self.invoke("import").returncode, 0)
        self.assertIn("height=100 ", self.done.read_text())

    def test_output_path_conflicts_leave_the_input_intact(self):
        original = self.package.read_bytes()
        alias = self.work / "log-link"
        os.link(self.package, alias)
        for log in (self.package, alias):
            with self.subTest(log=log.name):
                self.assertNotEqual(self.invoke("import", IMPORT_LOG=str(log)).returncode, 0)
                self.assertEqual(self.package.read_bytes(), original)
                self.assertFalse((self.work / "called").exists())

    def test_other_telemetry_cannot_confirm_an_import(self):
        result = self.invoke("import", MESSAGE="completed other operation")
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.done.exists())

    def test_default_profile_follows_a_changed_storage_path(self):
        profile = self.work / "config/mainnet-full-validation.toml"
        profile.parent.mkdir()
        profile.write_text('[storage]\npath="moved database"\n')
        result = self.invoke("import", DATA_DIR="", CONFIG="config/mainnet-full-validation.toml")
        self.assertEqual(result.returncode, 0, result.stderr)
        for file in ("mdbx.dat", ".import-complete"):
            self.assertTrue((self.work / "moved database" / file).exists())

    def test_failed_reimport_cannot_show_old_completion_for_new_package(self):
        self.assertEqual(self.invoke("import").returncode, 0)
        self.package.write_bytes(self.payload(103))
        result = self.invoke("import", STATUS="12")
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.done.exists())


if __name__ == "__main__":
    unittest.main()
