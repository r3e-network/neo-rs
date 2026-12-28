"""Exercise the deployment wrapper without a node, service or backup volume."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[2] / "deployment/mainnet/scripts/backup.sh"
BASH = shutil.which("bash")


@unittest.skipUnless(os.name == "posix" and BASH, "requires POSIX Bash")
class MainnetBackupTests(unittest.TestCase):
    def backup(self, stores, copies, mode="offline"):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        root = Path(work.name)
        script = root / "deployment/mainnet/scripts/backup.sh"
        script.parent.mkdir(parents=True)
        shutil.copyfile(SCRIPT, script)
        (root / "config").mkdir()
        (root / "Ledger1").touch()  # Matches a glob but is not the store Ledger[1].
        source = root / "checkpoint"
        source.mkdir()
        fields = "format=neo-rs-backup/1\n"
        if stores is not None:
            fields += f"stores={stores}\n"
        (source / "BACKUP_MANIFEST").write_text(fields, encoding="utf8")
        for name in copies:
            (source / name).mkdir()
            (source / name / "mdbx.dat").touch()

        def command(name, body):
            path = root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(f"#!{BASH}\nset -eu\n{body}\n", encoding="utf8")
            path.chmod(0o700)

        # Keep service management and retention completely local to this fixture.
        command("bin/id", "echo test")
        command("bin/hostname", "echo test")
        command("bin/systemctl", 'echo "$1" >> "$TRACE"')
        command("bin/find", 'echo retention >> "$TRACE"')
        command("bin/neo-node", '[[ ${@: -2:1} == --backup-dir ]]\ncp -R "$SOURCE" "${!#}"')
        command("scripts/backup-rocksdb.sh", '[[ $3 == --target ]]\ncp -R "$SOURCE" "$4"')
        for tool in ("cat", "cp", "cut", "date", "dirname", "du", "grep", "mkdir", "sed"):
            (root / "bin" / tool).symlink_to(shutil.which(tool))
        trace = root / "trace"
        result = subprocess.run(
            [BASH, script], cwd=root, capture_output=True, text=True, timeout=10,
            env={
                "PATH": str(root / "bin"), "TRACE": str(trace), "SOURCE": str(source),
                "INSTALL_DIR": ".", "CONFIG_DIR": "config", "BACKUP_DIR": "backups",
                "BACKUP_MODE": mode, "NEO_ADMIN_TOKEN": "test",
            },
        )
        (backup,) = (root / "backups").iterdir()
        return result, trace.read_text().splitlines(), (backup / "manifest.txt").is_file()

    def test_store_names_are_literal_in_both_modes(self):
        for mode in ("offline", "online"):
            with self.subTest(mode=mode):
                names = ("Ledger One", "App\tLogs", "Ledger[1]")
                result, trace, complete = self.backup(",".join(names), names, mode)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertTrue(complete)
                for name in names:
                    self.assertIn(f"store '{name}': complete", result.stdout)
                expected = ["is-active", "stop", "retention", "start"]
                self.assertEqual(trace, expected if mode == "offline" else ["is-active", "retention"])

    def test_missing_second_copy_restores_service_and_skips_retention(self):
        for mode in ("offline", "online"):
            with self.subTest(mode=mode):
                result, trace, complete = self.backup("Ledger One,App Logs", ["Ledger One"], mode)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("store 'App Logs' is incomplete (missing mdbx.dat)", result.stderr)
                self.assertFalse(complete)
                expected = ["is-active", "stop", "start"] if mode == "offline" else ["is-active"]
                self.assertEqual(trace, expected)

    def test_incomplete_or_ambiguous_store_list_never_completes(self):
        for stores in (
            None, "", "Ledger,", ",Ledger", "Ledger,,Logs", "Ledger\nstores=Logs",
            "Ledger\nstores=", "Ledger/.", ".", "Ledger\\Logs",
        ):
            with self.subTest(stores=stores):
                result, trace, complete = self.backup(stores, ["Ledger", "Logs"])
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("BACKUP_MANIFEST", result.stderr)
                self.assertFalse(complete)
                self.assertEqual(trace, ["is-active", "stop", "start"])
