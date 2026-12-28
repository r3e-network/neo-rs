"""Run the C# backup planner against fixtures with no host service access."""

import stat
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[2] / "deployment/mainnet/scripts/migration/migrate_from_csharp.sh"


@unittest.skipUnless(sys.platform.startswith("linux"), "Linux systemd helper")
class MigrationTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.source = self.root / "C# source"
        self.store = self.root / "node data"
        self.backup = self.root / "backup dir"
        (self.source / "Data_LevelDB_N3").mkdir(parents=True)
        (self.source / "wallet.json").write_bytes(b"fixture")
        fake = self.root / "systemctl"
        fake.write_text('#!/bin/sh\necho "$*" >> calls\nexit 1\n', encoding="utf-8")
        fake.chmod(0o700)

    def plan(self, backup, answer="yes", store=None):
        return subprocess.run(
            ["bash", str(SCRIPT)],
            cwd=self.root,
            env={
                "PATH": f"{self.root}:/usr/bin:/bin",
                "CSHARP_DATA_DIR": str(self.source),
                "NEORS_DATA_DIR": str(store or self.store),
                "BACKUP_DIR": str(backup),
            },
            umask=0o022,
            input=answer + "\n",
            text=True,
            capture_output=True,
            timeout=10,
            check=False,
        )

    def test_plan_keeps_private_backup_and_does_not_bootstrap(self):
        for answer, choice in [("yes", "signed MainNet catalog"), ("no", "replay from genesis")]:
            with self.subTest(choice=answer):
                backup = self.backup / answer
                run = self.plan(backup, answer)
                self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
                archive = backup / "csharp-data-backup.tar.gz"
                report = backup / "migration-report.txt"
                self.assertIn(choice, report.read_text(encoding="utf-8"))
                with tarfile.open(archive) as data:
                    self.assertEqual(data.extractfile("./wallet.json").read(), b"fixture")
                for path in (backup, archive, report):
                    self.assertEqual(stat.S_IMODE(path.stat().st_mode) & 0o077, 0)
                self.assertFalse(self.store.exists())
                self.assertEqual((self.source / "wallet.json").read_bytes(), b"fixture")

    def test_existing_backup_is_preserved_before_querying_service(self):
        self.backup.mkdir()
        report = self.backup / "migration-report.txt"
        report.write_bytes(b"previous")
        self.assertNotEqual(self.plan(self.backup).returncode, 0)
        self.assertEqual(report.read_bytes(), b"previous")
        self.assertEqual(list(self.backup.iterdir()), [report])
        self.assertFalse((self.root / "calls").exists())

    def test_overlapping_stores_and_symlink_aliases_are_rejected_before_any_action(self):
        alias = self.root / "alias"
        alias.symlink_to(self.source, target_is_directory=True)
        for backup, store in [
            (alias / "backup", self.store),
            (self.store / "backup", self.store),
            (self.backup, self.backup / "ledger"),
            (self.backup, alias),
            (self.backup, alias / "new"),
            (self.backup, self.root),
        ]:
            with self.subTest(backup=backup, store=store):
                self.assertNotEqual(self.plan(backup, store=store).returncode, 0)
                self.assertFalse(backup.exists())
                self.assertFalse((self.root / "calls").exists())
